//! Bounded Python package manager and dependency admission for plugins.
//!
//! Upstream PM (`pm/*`) owns uv workspaces, generation environments and the core checkout's
//! dependency lock. This port keeps a deliberately bounded, deterministic subset that fits the
//! native plugin CLI:
//!
//! * **declaration reading** (`python_dependencies` / `pip_dependencies` or an authored
//!   `pyproject.toml` `[project].dependencies`, `requires-python`, `python_runtime: external`);
//! * **admission** rejects direct URLs, local paths, editable/option-shaped requirements and
//!   malformed specs, normalizes names, ignores `hermes-agent` self references, warns about
//!   unbounded requirements and validates `requires-python` against the interpreter;
//! * **plan/install/remove/admit/verify** over a profile-local environment
//!   (`<profile>/pm/venv`) with an injectable [`PmRunner`], fail-closed confirmation for
//!   mutating actions and a network gate (`--offline` / explicit `allow_network`);
//! * **safe environment**: the child gets only safe OS variables plus package-manager constants
//!   (`PYTHONDONTWRITEBYTECODE`, `PYTHONNOUSERSITE`, `PIP_NO_INPUT`, isolated pip config/cache).
//!   Ambient credentials never cross. A runner timeout terminates the child's process group.
//!
//! `HERMES_PM_INTERPRETER` (or [`PmOptions::interpreter`]) injects an interpreter for install,
//! verification and uninstall commands, skipping venv creation. Tests use a fake script that logs
//! argv and prints the `HERMES_PM_VERIFY_JSON:` sentinel.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use hermes_config::document as doc;

use super::manifest::manifest_file;
use super::pm_receipt::PmReceipt;
use super::process::terminate_child_tree;

/// Default bounded PM command timeout (also configurable with `HERMES_PM_TIMEOUT_SECONDS`).
pub const DEFAULT_PM_TIMEOUT_SECONDS: u64 = 300;
/// Longest accepted PM command timeout.
pub const MAX_PM_TIMEOUT_SECONDS: u64 = 3600;
/// Verification sentinel printed by the Python dependency probe.
pub const PM_VERIFY_SENTINEL: &str = "HERMES_PM_VERIFY_JSON:";
const STATE_VERSION: u32 = 1;
const MAX_COMMAND_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_REQUIREMENT_CHARS: usize = 512;

const SAFE_ENV_KEYS: &[&str] = &[
    "PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM", "SHELL", "TMPDIR",
];
const SAFE_ENV_KEYS_CASE_INSENSITIVE: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "COMPUTERNAME",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
];

const VERIFY_SCRIPT: &str = r##"
import importlib.metadata
import json
import re
import sys

requirements = json.loads(sys.argv[1])
try:
    from packaging.requirements import Requirement
except Exception:
    Requirement = None


def normalize(name):
    return re.sub(r"[-_.]+", "-", str(name or "")).lower()


def fallback_name(raw):
    head = str(raw).split(";", 1)[0].strip()
    match = re.match(r"^([A-Za-z0-9][A-Za-z0-9._-]*)", head)
    return match.group(1) if match else ""


missing = []
present = []
for raw in requirements:
    if Requirement is not None:
        try:
            req = Requirement(raw)
            if req.marker is not None and not req.marker.evaluate():
                continue
            try:
                version = importlib.metadata.version(req.name)
            except importlib.metadata.PackageNotFoundError:
                missing.append(raw)
                continue
            if req.specifier and not req.specifier.contains(version, prereleases=True):
                missing.append(raw)
            else:
                present.append(raw)
            continue
        except Exception:
            pass
    name = fallback_name(raw)
    found = False
    if name:
        for dist in importlib.metadata.distributions():
            try:
                dist_name = dist.metadata.get("Name")
            except Exception:
                dist_name = None
            if dist_name and normalize(dist_name) == normalize(name):
                found = True
                break
    if found:
        present.append(raw)
    else:
        missing.append(raw)

print("HERMES_PM_VERIFY_JSON:" + json.dumps({"missing": missing, "present": present}), flush=True)
"##;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PmError {
    Declaration(String),
    Requirement(String),
    ConfirmationRequired(String),
    NetworkDisabled(String),
    Runner(String),
    Timeout { program: String, timeout: Duration },
    State(String),
}

impl std::fmt::Display for PmError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Declaration(message)
            | Self::Requirement(message)
            | Self::ConfirmationRequired(message)
            | Self::NetworkDisabled(message)
            | Self::Runner(message)
            | Self::State(message) => formatter.write_str(message),
            Self::Timeout { program, timeout } => write!(
                formatter,
                "PM command '{program}' timed out after {:.1}s; process group terminated",
                timeout.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for PmError {}

/// Effective Python dependency declaration for one plugin directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PythonDeclaration {
    pub requirements: Vec<String>,
    pub requires_python: Option<String>,
    pub pyproject: Option<PathBuf>,
    pub pyproject_installs: bool,
    pub external: bool,
    /// Normalized distribution name installed from an authored `pyproject.toml` plugin package
    /// (`[project].name`, falling back to the manifest name), tracked so remove/update can
    /// uninstall it from the profile PM environment.
    pub package_name: Option<String>,
}

impl PythonDeclaration {
    /// Requirements this declaration asks PM to install (external plugins install nothing).
    /// Direct URLs remain in the list so admission can refuse them explicitly.
    pub fn install_requirements(&self) -> Vec<String> {
        if self.external {
            return Vec::new();
        }
        self.requirements
            .iter()
            .filter(|spec| normalized_requirement_name(spec).as_deref() != Some("hermes-agent"))
            .cloned()
            .collect()
    }

    /// Whether the declaration asks for packages to enter the plugin environment.
    pub fn installs_packages(&self) -> bool {
        !self.external && (!self.install_requirements().is_empty() || self.pyproject_installs)
    }
}

fn read_manifest_value(dir: &Path) -> Result<Value, PmError> {
    let Some(path) = manifest_file(dir) else {
        return Ok(Value::Null);
    };
    let text = fs::read_to_string(&path).map_err(|error| {
        PmError::Declaration(format!(
            "Could not read plugin manifest {}: {error}",
            path.display()
        ))
    })?;
    let value = if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        serde_json::from_str::<Value>(&text).map_err(|error| {
            PmError::Declaration(format!(
                "Could not parse plugin manifest {}: {error}",
                path.display()
            ))
        })?
    } else {
        doc::parse_document(&text).map_err(|error| {
            PmError::Declaration(format!(
                "Could not parse plugin manifest {}: {error}",
                path.display()
            ))
        })?
    };
    if value.is_null() {
        return Ok(Value::Object(Default::default()));
    }
    if !value.is_object() {
        return Err(PmError::Declaration(format!(
            "Plugin manifest must be a mapping: {}",
            path.display()
        )));
    }
    Ok(value)
}

/// Read the effective Python dependency declaration for `plugin_dir`.
///
/// A `pyproject.toml` containing a `[project]` table owns packaging; tooling-only pyprojects fall
/// back to manifest `pip_dependencies` / `python_dependencies`. A `GENERATED by pm` pyproject is
/// ignored because PM owns that file. `python_runtime: external` installs nothing.
pub fn read_python_declaration(plugin_dir: &Path) -> Result<PythonDeclaration, PmError> {
    let manifest = read_manifest_value(plugin_dir)?;
    let external = manifest
        .get("python_runtime")
        .and_then(Value::as_str)
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("external"));

    let pyproject_path = plugin_dir.join("pyproject.toml");
    let mut requirements: Vec<String> = Vec::new();
    let mut requires_python: Option<String> = None;
    let mut pyproject_installs = false;
    let mut project_owned = false;
    let mut package_name: Option<String> = None;

    match fs::read_to_string(&pyproject_path) {
        Ok(text) => {
            let text = text.trim_start_matches('\u{feff}');
            if !text.contains("GENERATED by pm") {
                let document = text.parse::<toml::Table>().map_err(|error| {
                    PmError::Declaration(format!("Invalid pyproject.toml: {error}"))
                })?;
                if let Some(project) = document.get("project").and_then(toml::Value::as_table) {
                    project_owned = true;
                    if let Some(name) = project.get("name").and_then(toml::Value::as_str) {
                        package_name = normalized_requirement_name(name);
                    }
                    if let Some(deps) = project.get("dependencies") {
                        let Some(items) = deps.as_array() else {
                            return Err(PmError::Declaration(format!(
                                "invalid project.dependencies: {}",
                                pyproject_path.display()
                            )));
                        };
                        for item in items {
                            let Some(spec) = item.as_str() else {
                                return Err(PmError::Declaration(format!(
                                    "invalid project.dependencies: {}",
                                    pyproject_path.display()
                                )));
                            };
                            requirements.push(spec.to_owned());
                        }
                    }
                    if let Some(value) = project.get("requires-python") {
                        let Some(value) = value.as_str() else {
                            return Err(PmError::Declaration(format!(
                                "invalid project.requires-python: {}",
                                pyproject_path.display()
                            )));
                        };
                        requires_python = Some(value.trim().to_owned());
                    }
                    let uv = document
                        .get("tool")
                        .and_then(toml::Value::as_table)
                        .and_then(|tool| tool.get("uv"))
                        .and_then(toml::Value::as_table);
                    let optional_installs = project
                        .get("optional-dependencies")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|map| {
                            map.values().any(|value| {
                                value.as_array().is_some_and(|items| !items.is_empty())
                            })
                        });
                    let groups_install = document
                        .get("dependency-groups")
                        .and_then(toml::Value::as_table)
                        .is_some_and(|map| {
                            map.values().any(|value| {
                                value.as_array().is_some_and(|items| !items.is_empty())
                            })
                        });
                    let dev_installs = uv
                        .and_then(|uv| uv.get("dev-dependencies"))
                        .and_then(toml::Value::as_array)
                        .is_some_and(|items| !items.is_empty());
                    pyproject_installs = document.contains_key("build-system")
                        || uv
                            .and_then(|uv| uv.get("package"))
                            .and_then(toml::Value::as_bool)
                            == Some(true)
                        || optional_installs
                        || groups_install
                        || dev_installs;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(PmError::Declaration(
                "Cannot read plugin Python requirements: pyproject.toml".to_owned(),
            ));
        }
    }

    if !project_owned {
        for key in ["pip_dependencies", "python_dependencies"] {
            let Some(value) = manifest.get(key) else {
                continue;
            };
            if value.is_null() {
                continue;
            }
            let Some(items) = value.as_array() else {
                return Err(PmError::Declaration(format!("invalid {key} in manifest")));
            };
            for item in items {
                let Some(spec) = item.as_str() else {
                    return Err(PmError::Declaration(format!("invalid {key} in manifest")));
                };
                requirements.push(spec.to_owned());
            }
        }
    }

    let mut deduped = Vec::new();
    for spec in requirements {
        let spec = spec.trim().to_owned();
        if !deduped.contains(&spec) {
            deduped.push(spec);
        }
    }
    if external {
        deduped.clear();
        pyproject_installs = false;
    }
    if !pyproject_installs {
        package_name = None;
    } else if package_name.is_none() {
        package_name = manifest
            .get("name")
            .and_then(Value::as_str)
            .and_then(normalized_requirement_name);
    }
    Ok(PythonDeclaration {
        requirements: deduped,
        requires_python,
        pyproject: if pyproject_installs || project_owned {
            Some(pyproject_path)
        } else {
            None
        },
        pyproject_installs,
        external,
        package_name,
    })
}

/// Normalized canonical distribution name of a requirement spec, when discoverable.
pub fn normalized_requirement_name(spec: &str) -> Option<String> {
    let head = spec
        .split(['[', '<', '>', '=', '!', '~', ';', ' ', '\t'])
        .next()?;
    let head = head.trim();
    if head.is_empty()
        || head.starts_with('-')
        || !head
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        || !head
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return None;
    }
    let normalized = head.to_ascii_lowercase();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in normalized.chars() {
        if matches!(ch, '-' | '_' | '.') {
            if !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else {
            out.push(ch);
            last_dash = false;
        }
    }
    Some(out.trim_matches('-').to_owned())
}

/// One validated index requirement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RequirementPolicy {
    pub raw: String,
    pub name: String,
    pub has_upper_bound: bool,
    pub warnings: Vec<String>,
}

/// Conservatively validate a requirement spec. Direct URLs, paths, editable/option-shaped specs,
/// control characters and ambiguous characters are refused; PEP 508 index requirements with
/// extras, version specifiers and simple environment markers are accepted.
pub fn validate_requirement_spec(spec: &str) -> Result<RequirementPolicy, PmError> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err(PmError::Requirement(
            "Python requirement is empty".to_owned(),
        ));
    }
    if raw.len() > MAX_REQUIREMENT_CHARS {
        return Err(PmError::Requirement(format!(
            "Python requirement is too long ({} chars > {MAX_REQUIREMENT_CHARS})",
            raw.len()
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} contains control characters"
        )));
    }
    if raw.starts_with('-') {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} looks like an editable/option spec; only index requirements are admitted"
        )));
    }
    if raw.contains("://")
        || raw.starts_with("git+")
        || raw.contains("@")
        || raw.contains('\\')
        || raw.contains('/')
        || raw.contains("egg=")
    {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} is a direct URL or path requirement; only index requirements are admitted"
        )));
    }
    if let Some(bad) = raw.chars().find(|ch| {
        !(ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '.' | '_'
                    | '-'
                    | '['
                    | ']'
                    | '<'
                    | '>'
                    | '='
                    | '!'
                    | '~'
                    | '+'
                    | ','
                    | ';'
                    | '('
                    | ')'
                    | '*'
                    | '\''
                    | '"'
                    | ' '
                    | '\t'
            ))
    }) {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} contains unsupported character {bad:?}"
        )));
    }
    let Some(name) = normalized_requirement_name(raw) else {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} has an invalid package name"
        )));
    };
    if name == "hermes-agent" {
        return Ok(RequirementPolicy {
            raw: raw.to_owned(),
            name,
            has_upper_bound: true,
            warnings: vec!["ignoring hermes-agent self reference".to_owned()],
        });
    }
    // Split version specifier from markers, and validate brackets/equality operators enough to fail
    // closed on malformed specs before any child process sees them.
    let before_marker = raw.split(';').next().unwrap_or(raw).trim();
    let mut depth = 0i32;
    for ch in before_marker.chars() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth < 0 {
                    return Err(PmError::Requirement(format!(
                        "Python requirement {raw:?} has unbalanced extras brackets"
                    )));
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(PmError::Requirement(format!(
            "Python requirement {raw:?} has unbalanced extras brackets"
        )));
    }
    if let Some((_, marker)) = raw.split_once(';') {
        let marker = marker.trim();
        if marker.is_empty() || !marker_balanced(marker) {
            return Err(PmError::Requirement(format!(
                "Python requirement {raw:?} has an unsupported or unbalanced environment marker"
            )));
        }
    }
    let lower_name = raw.to_ascii_lowercase();
    let has_upper_bound = before_marker.contains('<')
        || before_marker.contains("==")
        || before_marker.contains("~=")
        || lower_name.trim_end().ends_with(".*");
    let mut warnings = Vec::new();
    if !has_upper_bound && before_marker.len() > name.len() {
        warnings.push(format!(
            "Python requirement {raw:?} has no upper bound; pin an upper bound (e.g. 'pkg>=1.0,<2')"
        ));
    } else if !has_upper_bound {
        warnings.push(format!(
            "Python requirement {raw:?} has no version bound; pin an upper bound (e.g. 'pkg>=1.0,<2')"
        ));
    }
    Ok(RequirementPolicy {
        raw: raw.to_owned(),
        name,
        has_upper_bound,
        warnings,
    })
}

fn marker_balanced(marker: &str) -> bool {
    let mut parens = 0i32;
    let mut quotes = 0usize;
    for ch in marker.chars() {
        match ch {
            '\'' | '"' => quotes = quotes.saturating_add(1),
            '(' if quotes.is_multiple_of(2) => parens += 1,
            ')' if quotes.is_multiple_of(2) => {
                parens -= 1;
                if parens < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    parens == 0 && quotes.is_multiple_of(2)
}

/// Result of dependency admission for one plugin/declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PmAdmission {
    pub admitted: bool,
    pub plugin: Option<String>,
    pub external: bool,
    pub requirements: Vec<String>,
    pub ignored_self_references: Vec<String>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub needs_network: bool,
    pub pyproject_installs: bool,
    pub requires_python: Option<String>,
}

/// Validate one requirement list without touching the filesystem or running commands.
pub fn admit_requirements(
    plugin: Option<&str>,
    declaration: &PythonDeclaration,
    target_python: Option<&str>,
) -> PmAdmission {
    let mut admission = PmAdmission {
        admitted: true,
        plugin: plugin.map(str::to_owned),
        external: declaration.external,
        requirements: Vec::new(),
        ignored_self_references: Vec::new(),
        errors: Vec::new(),
        warnings: Vec::new(),
        needs_network: false,
        pyproject_installs: declaration.pyproject_installs,
        requires_python: declaration.requires_python.clone(),
    };
    if declaration.external {
        return admission;
    }
    if declaration.pyproject_installs && declaration.install_requirements().is_empty() {
        admission.warnings.push(
            "pyproject.toml triggers package installation but declares no dependencies; the bounded PM installs only declared dependencies"
                .to_owned(),
        );
    }
    let mut seen_names = BTreeSet::new();
    for raw in &declaration.requirements {
        match validate_requirement_spec(raw) {
            Ok(policy) => {
                admission.warnings.extend(policy.warnings);
                if policy.name == "hermes-agent" {
                    admission
                        .ignored_self_references
                        .push(raw.trim().to_owned());
                    continue;
                }
                if !seen_names.insert(policy.name.clone()) {
                    admission.warnings.push(format!(
                        "duplicate Python requirement for package '{}'; first kept",
                        policy.name
                    ));
                    continue;
                }
                admission.requirements.push(policy.raw);
            }
            Err(error) => {
                admission.admitted = false;
                admission.errors.push(error.to_string());
            }
        }
    }
    if let Some(requires_python) = &declaration.requires_python
        && let Some(actual) = target_python
        && !python_version_satisfies(requires_python, actual)
    {
        admission.admitted = false;
        admission.errors.push(format!(
            "requires Python {requires_python}, but the PM interpreter is Python {actual}"
        ));
    }
    admission.needs_network = !admission.requirements.is_empty();
    admission
}

/// Admit a plugin directory's effective Python declaration.
pub fn admit_plugin_dir(
    plugin: &str,
    plugin_dir: &Path,
    target_python: Option<&str>,
) -> Result<PmAdmission, PmError> {
    let declaration = read_python_declaration(plugin_dir)?;
    Ok(admit_requirements(
        Some(plugin),
        &declaration,
        target_python,
    ))
}

fn parse_version(value: &str) -> Vec<u64> {
    value
        .split('.')
        .map(|part| {
            part.chars()
                .take_while(|ch| ch.is_ascii_digit())
                .collect::<String>()
                .parse::<u64>()
                .unwrap_or(0)
        })
        .collect()
}

fn compare_versions(left: &[u64], right: &[u64]) -> std::cmp::Ordering {
    let length = left.len().max(right.len());
    for index in 0..length {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            std::cmp::Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    std::cmp::Ordering::Equal
}

/// Small bounded PEP 440-ish specifier check for `requires-python` admission.
pub fn python_version_satisfies(specifier: &str, version: &str) -> bool {
    let Some(version) = version
        .split_whitespace()
        .next()
        .map(|value| parse_version(value.split('+').next().unwrap_or(value)))
    else {
        return false;
    };
    for clause in specifier.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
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
        } else if let Some(rest) = clause.strip_prefix("~=") {
            ("~=", rest)
        } else if let Some(rest) = clause.strip_prefix('~') {
            ("~", rest)
        } else {
            return false;
        };
        let target = target.trim();
        if target.is_empty()
            || !target
                .split('.')
                .all(|segment| !segment.is_empty() && segment.chars().all(|ch| ch.is_ascii_digit()))
        {
            return false;
        }
        let target = parse_version(target);
        let ordering = compare_versions(&version, &target);
        let ok = match operator {
            ">=" => ordering != std::cmp::Ordering::Less,
            "<=" => ordering != std::cmp::Ordering::Greater,
            "==" => ordering == std::cmp::Ordering::Equal,
            "!=" => ordering != std::cmp::Ordering::Equal,
            ">" => ordering == std::cmp::Ordering::Greater,
            "<" => ordering == std::cmp::Ordering::Less,
            "~" | "~=" => {
                let prefix_len = if target.len() <= 2 {
                    1
                } else {
                    target.len() - 1
                };
                ordering != std::cmp::Ordering::Less
                    && version.len() >= prefix_len
                    && target.len() >= prefix_len
                    && version[..prefix_len] == target[..prefix_len]
            }
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// One package-manager command step. `env` is the complete fail-closed child environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PmCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PmCommandOutput {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

/// Injectable command runner used by PM operations and deterministic tests.
pub trait PmRunner: Send + Sync {
    fn run(&self, command: &PmCommand) -> Result<PmCommandOutput, PmError>;
}

/// Production process runner: spawns in its own process group, scrubs the environment to the
/// command's map, caps output and terminates the process group on timeout.
#[derive(Clone, Debug, Default)]
pub struct ProcessPmRunner {
    pub ambient_env: Option<BTreeMap<String, String>>,
}

impl ProcessPmRunner {
    pub fn from_env(ambient: Option<BTreeMap<String, String>>) -> Self {
        Self {
            ambient_env: ambient,
        }
    }
}

impl PmRunner for ProcessPmRunner {
    fn run(&self, command: &PmCommand) -> Result<PmCommandOutput, PmError> {
        let mut child = Command::new(&command.program);
        child
            .args(&command.args)
            .current_dir(&command.cwd)
            .env_clear();
        for (key, value) in &command.env {
            child.env(key, value);
        }
        child
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            child.process_group(0);
        }
        let mut spawned = child.spawn().map_err(|error| {
            PmError::Runner(format!(
                "failed to start PM command '{}': {error}",
                command.program
            ))
        })?;
        let stdout_reader = spawned.stdout.take().map(read_bounded);
        let stderr_reader = spawned.stderr.take().map(read_bounded);
        let deadline = Instant::now() + command.timeout;
        let status = loop {
            match spawned.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    terminate_child_tree(&mut spawned, Duration::from_millis(500));
                    return Err(PmError::Timeout {
                        program: command.program.clone(),
                        timeout: command.timeout,
                    });
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(error) => {
                    terminate_child_tree(&mut spawned, Duration::from_millis(200));
                    return Err(PmError::Runner(format!(
                        "PM command '{}' wait failed: {error}",
                        command.program
                    )));
                }
            }
        };
        let stdout = stdout_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr = stderr_reader
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        Ok(PmCommandOutput {
            status: status.code(),
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            success: status.success(),
        })
    }
}

fn read_bounded<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if output.len() < MAX_COMMAND_OUTPUT_BYTES {
                        let room = MAX_COMMAND_OUTPUT_BYTES - output.len();
                        output.extend_from_slice(&buffer[..count.min(room)]);
                    }
                }
            }
        }
        output
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PmAction {
    Plan,
    Install,
    Update,
    Remove,
    Admit,
    Verify,
    Node,
}

#[derive(Clone, Debug)]
pub struct PmOptions {
    pub offline: bool,
    pub allow_network: bool,
    pub confirmed: bool,
    /// Pass `--upgrade` to pip install/update operations.
    pub upgrade: bool,
    pub timeout: Duration,
    pub interpreter: Option<PathBuf>,
    pub ambient_env: Option<BTreeMap<String, String>>,
    /// Optional PyPI release-age policy (`plugins.pm.release_age_days`): pip receives
    /// `--uploaded-prior-to=<now - days>` on resolution commands.
    pub release_age_days: Option<u32>,
    /// Injectable clock for deterministic release-age cutoffs in tests.
    pub clock_epoch_seconds: Option<i64>,
}

impl Default for PmOptions {
    fn default() -> Self {
        Self {
            offline: false,
            allow_network: true,
            confirmed: false,
            upgrade: false,
            timeout: Duration::from_secs(DEFAULT_PM_TIMEOUT_SECONDS),
            interpreter: None,
            ambient_env: None,
            release_age_days: None,
            clock_epoch_seconds: None,
        }
    }
}

impl PmOptions {
    /// Fail-closed default for mutating operations invoked from non-interactive callers.
    pub fn gated(confirmed: bool, offline: bool) -> Self {
        Self {
            offline,
            allow_network: !offline,
            confirmed,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_upgrade(mut self, upgrade: bool) -> Self {
        self.upgrade = upgrade;
        self
    }

    /// Enable a bounded release-age policy: packages uploaded within `days` days are excluded.
    /// `0` or out-of-range values disable the policy (bounded to 3650 days).
    #[must_use]
    pub fn with_release_age_days(mut self, days: Option<u32>) -> Self {
        self.release_age_days = days.filter(|days| (1..=3650).contains(days));
        self
    }

    /// Inject the clock used to compute the release-age cutoff (tests).
    #[must_use]
    pub fn with_clock(mut self, epoch_seconds: i64) -> Self {
        self.clock_epoch_seconds = Some(epoch_seconds);
        self
    }

    /// ISO-8601 UTC cutoff passed to pip as `--uploaded-prior-to`, when release-age is enabled.
    pub fn release_age_cutoff(&self) -> Option<String> {
        let days = self.release_age_days?;
        let now = self.clock_epoch_seconds.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs() as i64)
        });
        let cutoff = now.checked_sub(i64::from(days) * 86_400)?;
        DateTime::<Utc>::from_timestamp(cutoff, 0)
            .map(|value| value.format("%Y-%m-%dT%H:%M:%SZ").to_string())
    }

    /// Resolve `HERMES_PM_TIMEOUT_SECONDS` with the same bounded clamping as plugin timeouts.
    pub fn with_env_timeout(mut self) -> Self {
        if let Ok(value) = std::env::var("HERMES_PM_TIMEOUT_SECONDS")
            && let Ok(seconds) = value.trim().parse::<f64>()
            && seconds.is_finite()
            && seconds > 0.0
        {
            self.timeout = Duration::from_secs_f64(seconds.min(MAX_PM_TIMEOUT_SECONDS as f64));
        }
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmPlanStep {
    pub id: String,
    pub description: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env_keys: Vec<String>,
    pub requires_network: bool,
    pub mutates: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmPlan {
    pub action: PmAction,
    pub profile: PathBuf,
    pub plugin: Option<String>,
    pub environment: PathBuf,
    pub requirements: Vec<String>,
    pub warnings: Vec<String>,
    pub needs_confirmation: bool,
    pub needs_network: bool,
    pub offline: bool,
    pub steps: Vec<PmPlanStep>,
    pub no_op: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PmOutcome {
    pub action: PmAction,
    pub plugin: Option<String>,
    pub requirements: Vec<String>,
    pub executed_steps: Vec<String>,
    pub missing: Vec<String>,
    pub warnings: Vec<String>,
    pub no_op: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PmState {
    pub version: u32,
    #[serde(default)]
    pub owners: BTreeMap<String, PmOwnerState>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PmOwnerState {
    pub requirements: Vec<String>,
    #[serde(default)]
    pub verified: bool,
    pub environment: PathBuf,
    /// Deterministic SHA-256 digest of the sorted requirement set (lock integrity marker).
    #[serde(default)]
    pub requirements_hash: String,
    /// Distribution installed from an authored `pyproject.toml` plugin package, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_package: Option<String>,
}

/// Durable requirement lock artifact (`<profile>/pm/lock.json`), mirroring the state owners.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PmLock {
    pub version: u32,
    #[serde(default)]
    pub owners: BTreeMap<String, PmLockOwner>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PmLockOwner {
    pub requirements: Vec<String>,
    pub requirements_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_package: Option<String>,
}

/// Deterministic hash of a requirement set (normalized names sorted, original specs included).
pub fn requirement_set_hash(requirements: &[String]) -> String {
    let mut entries: Vec<(String, String)> = requirements
        .iter()
        .map(|raw| {
            (
                normalized_requirement_name(raw).unwrap_or_else(|| raw.trim().to_ascii_lowercase()),
                raw.trim().to_owned(),
            )
        })
        .collect();
    entries.sort();
    entries.dedup();
    let mut hasher = Sha256::new();
    for (name, raw) in entries {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(raw.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut encoded = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(encoded, "{byte:02x}");
    }
    encoded
}

pub fn pm_root(profile: &Path) -> PathBuf {
    profile.join("pm")
}

pub fn pm_environment_dir(profile: &Path) -> PathBuf {
    pm_root(profile).join("venv")
}

pub fn pm_venv_python(profile: &Path) -> PathBuf {
    let environment = pm_environment_dir(profile);
    if cfg!(windows) {
        environment.join("Scripts").join("python.exe")
    } else {
        environment.join("bin").join("python")
    }
}

pub fn pm_state_path(profile: &Path) -> PathBuf {
    pm_root(profile).join("state.json")
}

pub fn pm_lock_path(profile: &Path) -> PathBuf {
    pm_root(profile).join("lock.json")
}

pub fn pm_cache_dir(profile: &Path) -> PathBuf {
    profile.join("cache").join("pm")
}

fn interpreter_override(options: &PmOptions) -> Option<PathBuf> {
    if let Some(path) = &options.interpreter {
        return Some(path.clone());
    }
    std::env::var("HERMES_PM_INTERPRETER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn base_python(options: &PmOptions) -> String {
    if let Some(path) = interpreter_override(options) {
        return path.to_string_lossy().into_owned();
    }
    if let Ok(value) = std::env::var("HERMES_PM_PYTHON")
        && !value.trim().is_empty()
    {
        return value.trim().to_owned();
    }
    if cfg!(windows) {
        "python".to_owned()
    } else {
        "python3".to_owned()
    }
}

fn active_python(profile: &Path, options: &PmOptions) -> String {
    if let Some(path) = interpreter_override(options) {
        return path.to_string_lossy().into_owned();
    }
    if pm_venv_python(profile).is_file() {
        return pm_venv_python(profile).to_string_lossy().into_owned();
    }
    base_python(options)
}

fn is_safe_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    SAFE_ENV_KEYS.contains(&key)
        || SAFE_ENV_KEYS_CASE_INSENSITIVE
            .iter()
            .any(|safe| *safe == upper)
        || key.starts_with("XDG_")
}

/// Validate one forwarded mirror/transport value: non-empty, bounded, no control/NUL bytes;
/// URL settings must be http(s). Fail-closed to `None` on anything suspicious.
fn sanitize_mirror_value(value: &str, require_url: bool) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.chars().any(char::is_control)
        || trimmed.contains('\0')
    {
        return None;
    }
    if require_url && !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Fail-closed environment for PM subprocesses. Public so unit tests can assert ambient
/// credentials never cross into package-manager commands.
pub fn build_pm_env(
    profile: &Path,
    options: &PmOptions,
    ambient: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (key, value) in ambient {
        if is_safe_env_key(key) && value.len() <= 64 * 1024 && !value.contains('\0') {
            env.insert(key.clone(), value.clone());
        }
    }
    // Mirror / index policy: forward a narrow, validated allowlist of package-index knobs so a
    // configured PyPI mirror still resolves while ambient credentials stay scrubbed. A pip-only
    // mirror (`PIP_INDEX_URL`) is preferred; `UV_INDEX_URL` bridges when pip has none.
    for key in [
        "PIP_INDEX_URL",
        "PIP_EXTRA_INDEX_URL",
        "PIP_TRUSTED_HOST",
        "PIP_CERT",
        "PIP_CLIENT_CERT",
        "PIP_PROXY",
        "PIP_TIMEOUT",
        "PIP_RETRIES",
    ] {
        let url_key = matches!(key, "PIP_INDEX_URL" | "PIP_EXTRA_INDEX_URL" | "PIP_PROXY");
        if let Some(value) = ambient
            .get(key)
            .and_then(|value| sanitize_mirror_value(value, url_key))
        {
            env.insert(key.to_owned(), value);
        }
    }
    if !env.contains_key("PIP_INDEX_URL")
        && let Some(value) = ambient
            .get("UV_INDEX_URL")
            .and_then(|value| sanitize_mirror_value(value, true))
    {
        env.insert("PIP_INDEX_URL".to_owned(), value);
    }
    env.insert(
        "HERMES_HOME".to_owned(),
        profile.to_string_lossy().into_owned(),
    );
    env.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
    env.insert("PYTHONNOUSERSITE".to_owned(), "1".to_owned());
    env.insert("PIP_NO_INPUT".to_owned(), "1".to_owned());
    env.insert("PIP_DISABLE_PIP_VERSION_CHECK".to_owned(), "1".to_owned());
    env.insert(
        "PIP_CONFIG_FILE".to_owned(),
        if cfg!(windows) { "NUL" } else { "/dev/null" }.to_owned(),
    );
    env.insert(
        "PIP_CACHE_DIR".to_owned(),
        pm_cache_dir(profile)
            .join("pip")
            .to_string_lossy()
            .into_owned(),
    );
    env.insert(
        "HERMES_PM_OFFLINE".to_owned(),
        if options.offline { "1" } else { "0" }.to_owned(),
    );
    if options.offline {
        env.insert("PIP_NO_INDEX".to_owned(), "1".to_owned());
    }
    env
}

fn env_for_plan(profile: &Path, options: &PmOptions) -> BTreeMap<String, String> {
    let ambient = options
        .ambient_env
        .clone()
        .unwrap_or_else(|| std::env::vars().collect());
    build_pm_env(profile, options, &ambient)
}

#[allow(clippy::too_many_arguments)]
fn step(
    profile: &Path,
    options: &PmOptions,
    id: &str,
    description: &str,
    program: &str,
    args: Vec<String>,
    requires_network: bool,
    mutates: bool,
) -> PmPlanStep {
    PmPlanStep {
        id: id.to_owned(),
        description: description.to_owned(),
        program: program.to_owned(),
        args,
        cwd: profile.to_path_buf(),
        env_keys: env_for_plan(profile, options).keys().cloned().collect(),
        requires_network,
        mutates,
    }
}

fn command_for_step(profile: &Path, options: &PmOptions, step: &PmPlanStep) -> PmCommand {
    PmCommand {
        program: step.program.clone(),
        args: step.args.clone(),
        cwd: step.cwd.clone(),
        env: env_for_plan(profile, options),
        timeout: options.timeout,
    }
}

fn verify_args(requirements: &[String]) -> Result<Vec<String>, PmError> {
    let encoded = serde_json::to_string(requirements)
        .map_err(|error| PmError::Runner(format!("encode requirements: {error}")))?;
    Ok(vec![
        "-I".to_owned(),
        "-c".to_owned(),
        VERIFY_SCRIPT.to_owned(),
        encoded,
    ])
}

fn build_plan(
    profile: &Path,
    action: PmAction,
    plugin: Option<&str>,
    requirements: &[String],
    options: &PmOptions,
    warnings: Vec<String>,
) -> Result<PmPlan, PmError> {
    build_plan_with_package(
        profile,
        action,
        plugin,
        requirements,
        options,
        warnings,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_plan_with_package(
    profile: &Path,
    action: PmAction,
    plugin: Option<&str>,
    requirements: &[String],
    options: &PmOptions,
    warnings: Vec<String>,
    plugin_package: Option<&Path>,
) -> Result<PmPlan, PmError> {
    let environment = pm_environment_dir(profile);
    let mut steps = Vec::new();
    let override_interpreter = interpreter_override(options).is_some();
    let mut needs_confirmation = false;
    let mut needs_network = false;

    let installs_requirements = matches!(
        action,
        PmAction::Install | PmAction::Plan | PmAction::Update
    ) && !requirements.is_empty();
    let installs_package = matches!(
        action,
        PmAction::Install | PmAction::Plan | PmAction::Update
    ) && plugin_package.is_some();

    if installs_requirements || installs_package {
        needs_confirmation = true;
        needs_network = installs_requirements;
        if !override_interpreter && !pm_venv_python(profile).is_file() {
            steps.push(step(
                profile,
                options,
                "create_environment",
                "create the profile-local PM virtual environment",
                &base_python(options),
                vec![
                    "-m".to_owned(),
                    "venv".to_owned(),
                    environment.to_string_lossy().into_owned(),
                ],
                false,
                true,
            ));
        }
        if installs_requirements {
            let python = active_python(profile, options);
            let mut args = vec![
                "-m".to_owned(),
                "pip".to_owned(),
                "install".to_owned(),
                "--no-input".to_owned(),
                "--disable-pip-version-check".to_owned(),
            ];
            if options.offline {
                args.push("--no-index".to_owned());
            }
            if options.upgrade {
                args.push("--upgrade".to_owned());
            }
            if let Some(cutoff) = options.release_age_cutoff() {
                args.push(format!("--uploaded-prior-to={cutoff}"));
            }
            args.extend(requirements.iter().cloned());
            steps.push(step(
                profile,
                options,
                "install_requirements",
                "install admitted Python requirements into the profile PM environment",
                &python,
                args,
                true,
                true,
            ));
        }
        if let Some(plugin_dir) = plugin_package {
            let python = active_python(profile, options);
            let mut args = vec![
                "-m".to_owned(),
                "pip".to_owned(),
                "install".to_owned(),
                "--no-input".to_owned(),
                "--disable-pip-version-check".to_owned(),
            ];
            if options.offline {
                args.push("--no-index".to_owned());
            }
            if options.upgrade {
                args.push("--upgrade".to_owned());
            }
            args.push("--no-deps".to_owned());
            args.push(plugin_dir.to_string_lossy().into_owned());
            steps.push(step(
                profile,
                options,
                "install_plugin_package",
                "install the plugin package declared by pyproject.toml into the profile PM environment",
                &python,
                args,
                false,
                true,
            ));
        }
        if installs_requirements {
            let python = active_python(profile, options);
            let verify = verify_args(requirements)?;
            steps.push(step(
                profile,
                options,
                "verify_requirements",
                "verify every declared requirement is satisfied by the PM environment",
                &python,
                verify,
                false,
                false,
            ));
        }
    } else if action == PmAction::Verify {
        if requirements.is_empty() {
            return Ok(PmPlan {
                action,
                profile: profile.to_path_buf(),
                plugin: plugin.map(str::to_owned),
                environment,
                requirements: Vec::new(),
                warnings,
                needs_confirmation: false,
                needs_network: false,
                offline: options.offline,
                steps: Vec::new(),
                no_op: true,
            });
        }
        let python = active_python(profile, options);
        steps.push(step(
            profile,
            options,
            "verify_requirements",
            "verify every declared requirement is satisfied by the PM environment",
            &python,
            verify_args(requirements)?,
            false,
            false,
        ));
    } else if action == PmAction::Remove && !requirements.is_empty() {
        needs_confirmation = true;
        let python = active_python(profile, options);
        let mut args = vec![
            "-m".to_owned(),
            "pip".to_owned(),
            "uninstall".to_owned(),
            "-y".to_owned(),
        ];
        args.extend(requirements.iter().cloned());
        steps.push(step(
            profile,
            options,
            "uninstall_requirements",
            "uninstall recorded Python requirements from the profile PM environment",
            &python,
            args,
            false,
            true,
        ));
    }
    Ok(PmPlan {
        action,
        profile: profile.to_path_buf(),
        plugin: plugin.map(str::to_owned),
        environment,
        requirements: requirements.to_vec(),
        warnings,
        needs_confirmation,
        needs_network,
        offline: options.offline,
        no_op: steps.is_empty(),
        steps,
    })
}

fn validated_admitted(
    plugin: Option<&str>,
    declaration: &PythonDeclaration,
    target_python: Option<&str>,
) -> Result<(PmAdmission, Vec<String>), PmError> {
    let admission = admit_requirements(plugin, declaration, target_python);
    if !admission.admitted {
        return Err(PmError::Requirement(format!(
            "Python dependency admission refused{}: {}",
            plugin
                .map(|name| format!(" for '{name}'"))
                .unwrap_or_default(),
            admission.errors.join("; ")
        )));
    }
    let requirements = admission.requirements.clone();
    Ok((admission, requirements))
}

/// Build a deterministic plan for installing one plugin directory's declared dependencies.
pub fn plan_plugin_install(
    profile: &Path,
    plugin: &str,
    plugin_dir: &Path,
    options: &PmOptions,
) -> Result<(PmPlan, PmAdmission), PmError> {
    let declaration = read_python_declaration(plugin_dir)?;
    let (admission, requirements) = validated_admitted(Some(plugin), &declaration, None)?;
    let plugin_package = declaration.pyproject_installs.then_some(plugin_dir);
    let previous_package = owner_plugin_package(profile, plugin);
    let current_package = if declaration.pyproject_installs {
        declaration.package_name.as_deref()
    } else {
        None
    };
    let stale = stale_plugin_packages(previous_package.as_deref(), current_package);
    let mut plan = build_plan_with_package(
        profile,
        PmAction::Install,
        Some(plugin),
        &requirements,
        options,
        admission.warnings.clone(),
        plugin_package,
    )?;
    append_uninstall_plugin_package(profile, options, &mut plan, &stale);
    Ok((plan, admission))
}

/// Build a plan for arbitrary requirements supplied on the command line / API.
pub fn plan_requirements(
    profile: &Path,
    action: PmAction,
    plugin: Option<&str>,
    requirements: &[String],
    options: &PmOptions,
) -> Result<PmPlan, PmError> {
    let mut validated = Vec::new();
    let mut warnings = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in requirements {
        let policy = validate_requirement_spec(raw)?;
        warnings.extend(policy.warnings);
        if policy.name == "hermes-agent" {
            warnings.push("ignoring hermes-agent self reference".to_owned());
            continue;
        }
        if seen.insert(policy.name) {
            validated.push(policy.raw);
        }
    }
    build_plan(profile, action, plugin, &validated, options, warnings)
}

/// Build a plan for verifying one plugin directory's declared dependencies.
pub fn plan_plugin_verify(
    profile: &Path,
    plugin: &str,
    plugin_dir: &Path,
    options: &PmOptions,
) -> Result<(PmPlan, PmAdmission), PmError> {
    let declaration = read_python_declaration(plugin_dir)?;
    let (admission, requirements) = validated_admitted(Some(plugin), &declaration, None)?;
    let plan = build_plan(
        profile,
        PmAction::Verify,
        Some(plugin),
        &requirements,
        options,
        admission.warnings.clone(),
    )?;
    Ok((plan, admission))
}

/// Admit a plugin directory without running commands or writing state.
pub fn admit_plugin(plugin: &str, plugin_dir: &Path) -> Result<PmAdmission, PmError> {
    admit_plugin_dir(plugin, plugin_dir, None)
}

fn run_step(
    profile: &Path,
    options: &PmOptions,
    runner: &dyn PmRunner,
    step: &PmPlanStep,
) -> Result<PmCommandOutput, PmError> {
    let command = command_for_step(profile, options, step);
    let output = runner.run(&command)?;
    if !output.success {
        let detail = output
            .stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .or_else(|| {
                output
                    .stdout
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
            })
            .unwrap_or("no output");
        let detail: String = detail.trim().chars().take(400).collect();
        return Err(PmError::Runner(format!(
            "PM step '{}' failed (exit {:?}): {detail}",
            step.id, output.status
        )));
    }
    Ok(output)
}

fn parse_verify_output(output: &PmCommandOutput) -> Result<(Vec<String>, Vec<String>), PmError> {
    let line = output
        .stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix(PM_VERIFY_SENTINEL))
        .ok_or_else(|| {
            PmError::Runner("Python dependency verification produced no result".to_owned())
        })?;
    let payload: Value = serde_json::from_str(line).map_err(|error| {
        PmError::Runner(format!(
            "Python dependency verification returned invalid JSON: {error}"
        ))
    })?;
    let collect = |key: &str| -> Vec<String> {
        payload
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok((collect("missing"), collect("present")))
}

fn read_state(profile: &Path) -> Result<PmState, PmError> {
    let path = pm_state_path(profile);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PmState {
                version: STATE_VERSION,
                owners: BTreeMap::new(),
            });
        }
        Err(error) => {
            return Err(PmError::State(format!(
                "read PM state {}: {error}",
                path.display()
            )));
        }
    };
    let mut state: PmState = serde_json::from_str(&text)
        .map_err(|error| PmError::State(format!("parse PM state {}: {error}", path.display())))?;
    if state.version > STATE_VERSION {
        return Err(PmError::State(format!(
            "PM state {} uses unsupported version {} (this build supports up to {STATE_VERSION})",
            path.display(),
            state.version
        )));
    }
    state.version = STATE_VERSION;
    for owner in state.owners.values_mut() {
        if owner.requirements_hash.is_empty() {
            owner.requirements_hash = requirement_set_hash(&owner.requirements);
        }
    }
    Ok(state)
}

/// Read all recorded PM owners (for `hermes pm list` and lock inspection).
pub fn list_pm_owners(profile: &Path) -> Result<BTreeMap<String, PmOwnerState>, PmError> {
    Ok(read_state(profile)?.owners)
}

/// Read the requirement lock artifact, returning an empty lock when no PM state exists yet.
pub fn read_pm_lock(profile: &Path) -> Result<PmLock, PmError> {
    let path = pm_lock_path(profile);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PmLock {
                version: STATE_VERSION,
                owners: BTreeMap::new(),
            });
        }
        Err(error) => {
            return Err(PmError::State(format!(
                "read PM lock {}: {error}",
                path.display()
            )));
        }
    };
    let mut lock: PmLock = serde_json::from_str(&text)
        .map_err(|error| PmError::State(format!("parse PM lock {}: {error}", path.display())))?;
    if lock.version > STATE_VERSION {
        return Err(PmError::State(format!(
            "PM lock {} uses unsupported version {} (this build supports up to {STATE_VERSION})",
            path.display(),
            lock.version
        )));
    }
    lock.version = STATE_VERSION;
    Ok(lock)
}

fn lock_from_state(state: &PmState) -> PmLock {
    PmLock {
        version: STATE_VERSION,
        owners: state
            .owners
            .iter()
            .map(|(owner, entry)| {
                (
                    owner.clone(),
                    PmLockOwner {
                        requirements: entry.requirements.clone(),
                        requirements_hash: entry.requirements_hash.clone(),
                        plugin_package: entry.plugin_package.clone(),
                    },
                )
            })
            .collect(),
    }
}

fn write_lock(profile: &Path, lock: &PmLock) -> Result<(), PmError> {
    let root = pm_root(profile);
    fs::create_dir_all(&root)
        .map_err(|error| PmError::State(format!("create PM state dir: {error}")))?;
    let path = pm_lock_path(profile);
    let temporary = root.join(format!(
        ".lock.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let encoded = serde_json::to_vec_pretty(lock)
        .map_err(|error| PmError::State(format!("encode PM lock: {error}")))?;
    fs::write(&temporary, encoded)
        .map_err(|error| PmError::State(format!("write PM lock: {error}")))?;
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(PmError::State(format!(
            "publish PM lock {}",
            path.display()
        )));
    }
    Ok(())
}

fn write_state(profile: &Path, state: &PmState) -> Result<(), PmError> {
    let root = pm_root(profile);
    fs::create_dir_all(&root)
        .map_err(|error| PmError::State(format!("create PM state dir: {error}")))?;
    let path = pm_state_path(profile);
    let temporary = root.join(format!(
        ".state.{}.{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    let encoded = serde_json::to_vec_pretty(state)
        .map_err(|error| PmError::State(format!("encode PM state: {error}")))?;
    fs::write(&temporary, encoded)
        .map_err(|error| PmError::State(format!("write PM state: {error}")))?;
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(PmError::State(format!(
            "publish PM state {}",
            path.display()
        )));
    }
    write_lock(profile, &lock_from_state(state))
}

fn update_owner_state(
    profile: &Path,
    owner: &str,
    requirements: Option<Vec<String>>,
    verified: bool,
) -> Result<(), PmError> {
    let mut state = read_state(profile)?;
    match requirements {
        Some(requirements) => {
            let requirements_hash = requirement_set_hash(&requirements);
            let plugin_package = state
                .owners
                .get(owner)
                .and_then(|entry| entry.plugin_package.clone());
            state.owners.insert(
                owner.to_owned(),
                PmOwnerState {
                    requirements,
                    verified,
                    environment: pm_environment_dir(profile),
                    requirements_hash,
                    plugin_package,
                },
            );
        }
        None => {
            state.owners.remove(owner);
        }
    }
    write_state(profile, &state)
}

/// Record or clear the plugin-package distribution owned by an existing PM owner.
fn set_owner_plugin_package(
    profile: &Path,
    owner: &str,
    package: Option<String>,
) -> Result<(), PmError> {
    let package = package.and_then(|name| normalized_requirement_name(&name));
    let mut state = read_state(profile)?;
    let Some(entry) = state.owners.get_mut(owner) else {
        return Ok(());
    };
    if entry.plugin_package == package {
        return Ok(());
    }
    entry.plugin_package = package;
    write_state(profile, &state)
}

fn owner_plugin_package(profile: &Path, owner: &str) -> Option<String> {
    read_state(profile).ok().and_then(|state| {
        state
            .owners
            .get(owner)
            .and_then(|entry| entry.plugin_package.clone())
    })
}

fn stale_plugin_packages(previous: Option<&str>, current: Option<&str>) -> Vec<String> {
    match previous {
        Some(previous) if Some(previous) != current => vec![previous.trim().to_owned()],
        _ => Vec::new(),
    }
}

/// Append the `uninstall_plugin_package` step for a removed/replaced authored plugin package.
fn append_uninstall_plugin_package(
    profile: &Path,
    options: &PmOptions,
    plan: &mut PmPlan,
    packages: &[String],
) {
    let mut names: Vec<String> = Vec::new();
    for package in packages {
        let Some(name) = normalized_requirement_name(package) else {
            continue;
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return;
    }
    let python = active_python(profile, options);
    let mut args = vec![
        "-m".to_owned(),
        "pip".to_owned(),
        "uninstall".to_owned(),
        "-y".to_owned(),
    ];
    args.extend(names);
    plan.steps.push(step(
        profile,
        options,
        "uninstall_plugin_package",
        "uninstall the plugin package installed from pyproject.toml from the profile PM environment",
        &python,
        args,
        false,
        true,
    ));
    plan.needs_confirmation = true;
    plan.no_op = false;
}

fn check_gates(plan: &PmPlan, options: &PmOptions) -> Result<(), PmError> {
    if plan.no_op {
        return Ok(());
    }
    if plan.steps.iter().any(|step| step.mutates) && !options.confirmed {
        return Err(PmError::ConfirmationRequired(format!(
            "Python package changes require explicit confirmation (pass --yes / confirmed=true) before {}",
            match plan.action {
                PmAction::Install => "installing requirements",
                PmAction::Update => "updating requirements",
                PmAction::Remove => "removing requirements",
                _ => "running PM",
            }
        )));
    }
    if plan.steps.iter().any(|step| step.requires_network) && !options.allow_network {
        return Err(PmError::NetworkDisabled(format!(
            "Python package resolution requires network access, but network is disabled for this operation (offline/--offline). Refusing to run {}.",
            plan.requirements.join(", ")
        )));
    }
    Ok(())
}

fn action_label(action: &PmAction) -> &'static str {
    match action {
        PmAction::Plan => "plan",
        PmAction::Install => "install",
        PmAction::Update => "update",
        PmAction::Remove => "remove",
        PmAction::Admit => "admit",
        PmAction::Verify => "verify",
        PmAction::Node => "node",
    }
}

/// Execute a plan with the supplied runner and persist a PM sync receipt.
pub fn execute_plan(
    profile: &Path,
    options: &PmOptions,
    plan: &PmPlan,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let mut receipt = PmReceipt::begin(
        action_label(&plan.action),
        plan.plugin.as_deref(),
        &plan.requirements,
    );
    if let Err(error) = check_gates(plan, options) {
        let (code, detail) = match &error {
            PmError::ConfirmationRequired(message) => ("confirmation_required", message.clone()),
            PmError::NetworkDisabled(message) => ("network_disabled", message.clone()),
            _ => ("gate_refused", error.to_string()),
        };
        receipt.record_refusal(code, &detail);
        receipt.finalize(profile, "refused", 1, &plan.warnings);
        return Err(error);
    }
    let mut executed_steps = Vec::new();
    let mut missing = Vec::new();
    for step in &plan.steps {
        match run_step(profile, options, runner, step) {
            Ok(output) => {
                executed_steps.push(step.id.clone());
                if step.id == "verify_requirements" {
                    match parse_verify_output(&output) {
                        Ok((step_missing, _present)) => {
                            missing = step_missing;
                            receipt.record_step(&step.id, true, "verified");
                        }
                        Err(error) => {
                            receipt.record_step(&step.id, false, &error.to_string());
                            receipt.finalize(profile, "failed", 1, &plan.warnings);
                            return Err(error);
                        }
                    }
                } else {
                    receipt.record_step(&step.id, true, "");
                }
            }
            Err(error) => {
                receipt.record_step(&step.id, false, &error.to_string());
                receipt.finalize(profile, "failed", 1, &plan.warnings);
                return Err(error);
            }
        }
    }
    if !missing.is_empty() {
        let error = PmError::Runner(format!(
            "Python requirements still missing after PM operation: {}",
            missing.join(", ")
        ));
        receipt.record_refusal("missing_requirements", &missing.join(", "));
        receipt.record_step("verify_requirements", false, &missing.join(", "));
        receipt.finalize(profile, "failed", 1, &plan.warnings);
        return Err(error);
    }
    receipt.finalize(profile, "ok", 0, &plan.warnings);
    Ok(PmOutcome {
        action: plan.action.clone(),
        plugin: plan.plugin.clone(),
        requirements: plan.requirements.clone(),
        executed_steps,
        missing,
        warnings: plan.warnings.clone(),
        no_op: plan.no_op,
    })
}

/// Install one plugin's admitted requirements (or no-op when it declares none).
pub fn install_plugin_dependencies(
    profile: &Path,
    plugin: &str,
    plugin_dir: &Path,
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_env_timeout();
    let declaration = read_python_declaration(plugin_dir)?;
    let (_admission, requirements) = validated_admitted(Some(plugin), &declaration, None)?;
    let plugin_package = declaration.pyproject_installs.then_some(plugin_dir);
    let previous_package = owner_plugin_package(profile, plugin);
    let current_package = if declaration.pyproject_installs {
        declaration.package_name.clone()
    } else {
        None
    };
    let stale = stale_plugin_packages(previous_package.as_deref(), current_package.as_deref());
    let mut plan = build_plan_with_package(
        profile,
        PmAction::Install,
        Some(plugin),
        &requirements,
        &options,
        _admission.warnings.clone(),
        plugin_package,
    )?;
    append_uninstall_plugin_package(profile, &options, &mut plan, &stale);
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    if !plan.no_op || declaration.installs_packages() || !stale.is_empty() {
        update_owner_state(profile, plugin, Some(requirements), true)?;
        set_owner_plugin_package(profile, plugin, current_package)?;
    }
    Ok(outcome)
}

/// Install arbitrary requirements for an owner label (`cli` or a plugin id).
pub fn install_requirements(
    profile: &Path,
    owner: &str,
    requirements: &[String],
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_env_timeout();
    let plan = plan_requirements(
        profile,
        PmAction::Install,
        Some(owner),
        requirements,
        &options,
    )?;
    let validated = plan.requirements.clone();
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    let merged = merge_owner_requirements(profile, owner, validated)?;
    update_owner_state(profile, owner, Some(merged), true)?;
    Ok(outcome)
}

fn merge_owner_requirements(
    profile: &Path,
    owner: &str,
    new_requirements: Vec<String>,
) -> Result<Vec<String>, PmError> {
    let existing = read_state(profile)?
        .owners
        .get(owner)
        .map(|entry| entry.requirements.clone())
        .unwrap_or_default();
    let new_names: BTreeSet<String> = new_requirements
        .iter()
        .filter_map(|spec| normalized_requirement_name(spec))
        .collect();
    let mut merged: Vec<String> = existing
        .into_iter()
        .filter(|spec| {
            normalized_requirement_name(spec).is_none_or(|name| !new_names.contains(&name))
        })
        .collect();
    merged.extend(new_requirements);
    Ok(merged)
}

/// Update arbitrary requirements for an owner label (`cli` or a plugin id): pip runs with
/// `--upgrade` and the recorded lock hash is refreshed.
pub fn update_requirements(
    profile: &Path,
    owner: &str,
    requirements: &[String],
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_upgrade(true).with_env_timeout();
    let plan = plan_requirements(
        profile,
        PmAction::Update,
        Some(owner),
        requirements,
        &options,
    )?;
    let validated = plan.requirements.clone();
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    let merged = merge_owner_requirements(profile, owner, validated)?;
    update_owner_state(profile, owner, Some(merged), true)?;
    Ok(outcome)
}

/// Update one plugin's declared requirements (pip `--upgrade`; same admission/gates as install).
pub fn update_plugin_dependencies(
    profile: &Path,
    plugin: &str,
    plugin_dir: &Path,
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_upgrade(true).with_env_timeout();
    let declaration = read_python_declaration(plugin_dir)?;
    let (admission, requirements) = validated_admitted(Some(plugin), &declaration, None)?;
    let plugin_package = declaration.pyproject_installs.then_some(plugin_dir);
    let previous_package = owner_plugin_package(profile, plugin);
    let current_package = if declaration.pyproject_installs {
        declaration.package_name.clone()
    } else {
        None
    };
    let stale = stale_plugin_packages(previous_package.as_deref(), current_package.as_deref());
    let mut plan = build_plan_with_package(
        profile,
        PmAction::Update,
        Some(plugin),
        &requirements,
        &options,
        admission.warnings.clone(),
        plugin_package,
    )?;
    append_uninstall_plugin_package(profile, &options, &mut plan, &stale);
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    if !plan.no_op || declaration.installs_packages() || !stale.is_empty() {
        update_owner_state(profile, plugin, Some(requirements), true)?;
        set_owner_plugin_package(profile, plugin, current_package)?;
    }
    Ok(outcome)
}

/// Remove requirements recorded for an owner, or an explicit package list.
pub fn remove_requirements(
    profile: &Path,
    owner: Option<&str>,
    packages: &[String],
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_env_timeout();
    let mut requirements = Vec::new();
    let mut removed_packages = Vec::new();
    if packages.is_empty() {
        let owner = owner.ok_or_else(|| {
            PmError::Requirement(
                "PM remove needs --plugin <name> or one or more --package specs".to_owned(),
            )
        })?;
        let state = read_state(profile)?;
        let Some(entry) = state.owners.get(owner) else {
            return Ok(PmOutcome {
                action: PmAction::Remove,
                plugin: Some(owner.to_owned()),
                requirements: Vec::new(),
                executed_steps: Vec::new(),
                missing: Vec::new(),
                warnings: Vec::new(),
                no_op: true,
            });
        };
        requirements = entry.requirements.clone();
        if let Some(package) = &entry.plugin_package {
            removed_packages.push(package.clone());
        }
    } else {
        for raw in packages {
            let policy = validate_requirement_spec(raw)?;
            if !requirements.contains(&policy.raw) {
                requirements.push(policy.raw);
            }
        }
    }
    let mut plan = build_plan(
        profile,
        PmAction::Remove,
        owner,
        &requirements,
        &options,
        Vec::new(),
    )?;
    append_uninstall_plugin_package(profile, &options, &mut plan, &removed_packages);
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    if let Some(owner) = owner {
        if packages.is_empty() {
            update_owner_state(profile, owner, None, false)?;
        } else {
            let state = read_state(profile)?;
            if let Some(entry) = state.owners.get(owner) {
                let removed: BTreeSet<String> = requirements
                    .iter()
                    .filter_map(|spec| normalized_requirement_name(spec))
                    .collect();
                let remaining: Vec<String> = entry
                    .requirements
                    .iter()
                    .filter(|spec| {
                        normalized_requirement_name(spec)
                            .is_none_or(|name| !removed.contains(&name))
                    })
                    .cloned()
                    .collect();
                if remaining.is_empty() {
                    update_owner_state(profile, owner, None, false)?;
                } else {
                    update_owner_state(profile, owner, Some(remaining), false)?;
                }
            }
        }
    }
    Ok(outcome)
}

/// Verify one plugin's declared requirements in the PM environment.
pub fn verify_plugin_dependencies(
    profile: &Path,
    plugin: &str,
    plugin_dir: &Path,
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_env_timeout();
    let (plan, _admission) = plan_plugin_verify(profile, plugin, plugin_dir, &options)?;
    let outcome = execute_plan(profile, &options, &plan, runner)?;
    let mut state = read_state(profile)?;
    if let Some(entry) = state.owners.get_mut(plugin) {
        entry.verified = outcome.missing.is_empty();
        write_state(profile, &state)?;
    }
    Ok(outcome)
}

/// Verify arbitrary requirements without mutating state.
pub fn verify_requirements_only(
    profile: &Path,
    requirements: &[String],
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<PmOutcome, PmError> {
    let options = options.clone().with_env_timeout();
    let plan = plan_requirements(profile, PmAction::Verify, None, requirements, &options)?;
    execute_plan(profile, &options, &plan, runner)
}

/// A plugin's `package.json` (a regular file, never a symlink) opts into the Node sidecar.
pub fn node_sidecar_present(plugin_dir: &Path) -> bool {
    let path = plugin_dir.join("package.json");
    fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn node_program() -> String {
    if let Ok(value) = std::env::var("HERMES_PM_NPM")
        && !value.trim().is_empty()
    {
        return value.trim().to_owned();
    }
    if cfg!(windows) {
        "npm.cmd".to_owned()
    } else {
        "npm".to_owned()
    }
}

/// Scrub environment for plugin-local Node sidecar installs (`npm ci` / `npm install`).
fn build_node_env(
    profile: &Path,
    options: &PmOptions,
    ambient: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = build_pm_env(profile, options, ambient);
    env.insert("NPM_CONFIG_AUDIT".to_owned(), "false".to_owned());
    env.insert("NPM_CONFIG_FUND".to_owned(), "false".to_owned());
    env.insert("NPM_CONFIG_UPDATE_NOTIFIER".to_owned(), "false".to_owned());
    env.insert(
        "NPM_CONFIG_CACHE".to_owned(),
        pm_cache_dir(profile)
            .join("npm")
            .to_string_lossy()
            .into_owned(),
    );
    // npm mirror policy: explicit registry env only (validated http/https), no npmrc/ambient creds.
    if let Some(value) = ambient
        .get("NPM_CONFIG_REGISTRY")
        .or_else(|| ambient.get("npm_config_registry"))
        .and_then(|value| sanitize_mirror_value(value, true))
    {
        env.insert("NPM_CONFIG_REGISTRY".to_owned(), value);
    }
    env
}

/// Build the plugin-local Node sidecar step when `package.json` exists.
///
/// A `package-lock.json` (regular file) selects `npm ci`; otherwise `npm install`. The command
/// runs in the plugin directory with the scrubbed PM environment and writes only the plugin's
/// own `node_modules`.
pub fn plan_node_sidecar(
    profile: &Path,
    plugin_dir: &Path,
    options: &PmOptions,
) -> Option<PmPlanStep> {
    if !node_sidecar_present(plugin_dir) {
        return None;
    }
    let lock_path = plugin_dir.join("package-lock.json");
    let has_lockfile = fs::symlink_metadata(&lock_path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false);
    let command = if has_lockfile { "ci" } else { "install" };
    let mut args = vec![
        command.to_owned(),
        "--no-audit".to_owned(),
        "--no-fund".to_owned(),
    ];
    if options.offline {
        args.push("--offline".to_owned());
    }
    let ambient = options
        .ambient_env
        .clone()
        .unwrap_or_else(|| std::env::vars().collect());
    let env = build_node_env(profile, options, &ambient);
    Some(PmPlanStep {
        id: "node_sidecar".to_owned(),
        description: format!(
            "install plugin-local Node dependencies into {} with npm {command}",
            plugin_dir.display()
        ),
        program: node_program(),
        args,
        cwd: plugin_dir.to_path_buf(),
        env_keys: env.keys().cloned().collect(),
        requires_network: !options.offline,
        mutates: true,
    })
}

/// Run the plugin-local Node sidecar install (`npm ci` / `npm install`) through the injectable
/// [`PmRunner`]. Returns `Ok(None)` when the plugin declares no `package.json`.
pub fn install_node_sidecar(
    profile: &Path,
    plugin_dir: &Path,
    options: &PmOptions,
    runner: &dyn PmRunner,
) -> Result<Option<PmOutcome>, PmError> {
    let Some(step) = plan_node_sidecar(profile, plugin_dir, options) else {
        return Ok(None);
    };
    if !options.confirmed {
        return Err(PmError::ConfirmationRequired(
            "Node dependency installation requires explicit confirmation (pass --yes-node / confirmed=true)"
                .to_owned(),
        ));
    }
    let options = options.clone().with_env_timeout();
    let ambient = options
        .ambient_env
        .clone()
        .unwrap_or_else(|| std::env::vars().collect());
    let command = PmCommand {
        program: step.program.clone(),
        args: step.args.clone(),
        cwd: step.cwd.clone(),
        env: build_node_env(profile, &options, &ambient),
        timeout: options.timeout,
    };
    let plugin_name = plugin_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let mut receipt = PmReceipt::begin("node", Some(&plugin_name), &[]);
    let output = match runner.run(&command) {
        Ok(output) => output,
        Err(error) => {
            receipt.record_step("node_sidecar", false, &error.to_string());
            receipt.finalize(profile, "failed", 1, &[]);
            return Err(error);
        }
    };
    if !output.success {
        let detail = output
            .stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .or_else(|| {
                output
                    .stdout
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty())
            })
            .unwrap_or("no output");
        let detail: String = detail.trim().chars().take(400).collect();
        let error = PmError::Runner(format!(
            "PM step 'node_sidecar' failed (exit {:?}): {detail}",
            output.status
        ));
        receipt.record_step("node_sidecar", false, &error.to_string());
        receipt.finalize(profile, "failed", 1, &[]);
        return Err(error);
    }
    receipt.record_step("node_sidecar", true, &step.args.join(" "));
    receipt.finalize(profile, "ok", 0, &[]);
    Ok(Some(PmOutcome {
        action: PmAction::Node,
        plugin: Some(plugin_name),
        requirements: Vec::new(),
        executed_steps: vec![step.id],
        missing: Vec::new(),
        warnings: Vec::new(),
        no_op: false,
    }))
}

/// One PM doctor finding.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmDoctorFinding {
    pub severity: String,
    pub code: String,
    pub message: String,
}

/// Deterministic PM state/lock/environment integrity report (`hermes pm doctor`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmDoctorReport {
    pub profile: PathBuf,
    pub ok: bool,
    pub findings: Vec<PmDoctorFinding>,
    pub owners: usize,
    pub lock_owners: usize,
    pub interpreter: Option<String>,
    pub state_present: bool,
    pub lock_present: bool,
}

impl PmDoctorReport {
    fn push(&mut self, severity: &str, code: &str, message: impl Into<String>) {
        self.findings.push(PmDoctorFinding {
            severity: severity.to_owned(),
            code: code.to_owned(),
            message: message.into(),
        });
    }
}

/// Inspect PM durable state, lock agreement, interpreter availability and stale temp files.
pub fn doctor_pm(profile: &Path, options: &PmOptions) -> PmDoctorReport {
    let mut report = PmDoctorReport {
        profile: profile.to_path_buf(),
        ok: true,
        findings: Vec::new(),
        owners: 0,
        lock_owners: 0,
        interpreter: None,
        state_present: pm_state_path(profile).is_file(),
        lock_present: pm_lock_path(profile).is_file(),
    };
    let mut state = PmState {
        version: STATE_VERSION,
        owners: BTreeMap::new(),
    };
    if report.state_present {
        match read_state(profile) {
            Ok(loaded) => state = loaded,
            Err(error) => report.push("error", "state_invalid", error.to_string()),
        }
    }
    let mut lock = PmLock {
        version: STATE_VERSION,
        owners: BTreeMap::new(),
    };
    if report.lock_present {
        match read_pm_lock(profile) {
            Ok(loaded) => lock = loaded,
            Err(error) => report.push("error", "lock_invalid", error.to_string()),
        }
    } else if report.state_present && !state.owners.is_empty() {
        report.push(
            "error",
            "lock_missing",
            "PM state records owners but pm/lock.json is missing",
        );
    }
    if !report.state_present && !report.lock_present {
        report.push(
            "info",
            "not_initialized",
            "No PM state or lock recorded yet.",
        );
    }
    report.owners = state.owners.len();
    report.lock_owners = lock.owners.len();
    let expected_environment = pm_environment_dir(profile);
    for (owner, entry) in &state.owners {
        let expected_hash = requirement_set_hash(&entry.requirements);
        if entry.requirements_hash != expected_hash {
            report.push(
                "error",
                "owner_hash_mismatch",
                format!(
                    "owner '{owner}' requirements hash {} does not match state requirements ({expected_hash})",
                    if entry.requirements_hash.is_empty() {
                        "(empty)"
                    } else {
                        entry.requirements_hash.as_str()
                    }
                ),
            );
        }
        if entry.environment != expected_environment {
            report.push(
                "warning",
                "owner_environment_mismatch",
                format!(
                    "owner '{owner}' environment {} differs from {}",
                    entry.environment.display(),
                    expected_environment.display()
                ),
            );
        }
        for spec in &entry.requirements {
            if let Err(error) = validate_requirement_spec(spec) {
                report.push(
                    "error",
                    "invalid_requirement",
                    format!("owner '{owner}' requirement {spec:?}: {error}"),
                );
            }
        }
        match lock.owners.get(owner) {
            None => {
                if report.lock_present {
                    report.push(
                        "error",
                        "lock_owner_missing",
                        format!(
                            "owner '{owner}' is recorded in state but missing from pm/lock.json"
                        ),
                    );
                }
            }
            Some(lock_owner) => {
                if lock_owner.requirements_hash != expected_hash
                    || lock_owner.requirements != entry.requirements
                {
                    report.push(
                        "error",
                        "lock_state_mismatch",
                        format!(
                            "owner '{owner}' requirements differ between state.json and lock.json"
                        ),
                    );
                }
                if lock_owner.plugin_package != entry.plugin_package {
                    report.push(
                        "warning",
                        "lock_state_package_mismatch",
                        format!(
                            "owner '{owner}' plugin package differs between state.json and lock.json"
                        ),
                    );
                }
            }
        }
    }
    for owner in lock.owners.keys() {
        if !state.owners.contains_key(owner) {
            report.push(
                "warning",
                "lock_only_owner",
                format!("owner '{owner}' exists in pm/lock.json but not in state.json"),
            );
        }
    }
    if let Some(interpreter) = interpreter_override(options) {
        report.interpreter = Some(interpreter.to_string_lossy().into_owned());
        if !interpreter.is_file() {
            report.push(
                "error",
                "interpreter_missing",
                format!(
                    "configured PM interpreter {} does not exist",
                    interpreter.display()
                ),
            );
        }
    } else {
        let interpreter = pm_venv_python(profile);
        if interpreter.is_file() {
            report.interpreter = Some(interpreter.to_string_lossy().into_owned());
        } else {
            report.push(
                "warning",
                "environment_not_created",
                format!(
                    "PM environment interpreter {} does not exist yet",
                    interpreter.display()
                ),
            );
        }
    }
    let mut stale_temp_files = Vec::new();
    if let Ok(entries) = fs::read_dir(pm_root(profile)) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        (name.starts_with(".state.") || name.starts_with(".lock."))
                            && name.ends_with(".tmp")
                    })
            {
                stale_temp_files.push(path);
            }
        }
    }
    if !stale_temp_files.is_empty() {
        report.push(
            "warning",
            "stale_temp_file",
            format!(
                "{} stale PM temp file(s) present; run `hermes pm gc --yes`",
                stale_temp_files.len()
            ),
        );
    }
    report.ok = report
        .findings
        .iter()
        .all(|finding| finding.severity != "error");
    report
}

/// Result of `hermes pm gc` (bounded cleanup of stale temp files).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PmGcReport {
    pub removed_temp_files: Vec<PathBuf>,
    pub owners: usize,
    pub lock_owners: usize,
}

/// Remove PM atomic-write temp files left behind by interrupted operations (and stale temp
/// files under the receipt directory). Requires explicit confirmation.
pub fn gc_pm(profile: &Path, options: &PmOptions) -> Result<PmGcReport, PmError> {
    if !options.confirmed {
        return Err(PmError::ConfirmationRequired(
            "PM cleanup requires explicit confirmation (pass --yes / confirmed=true)".to_owned(),
        ));
    }
    let state = read_state(profile)?;
    let lock = read_pm_lock(profile)?;
    let mut removed_temp_files = Vec::new();
    for dir in [
        pm_root(profile),
        super::pm_receipt::pm_receipts_dir(profile),
    ] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_stale = path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with('.') && name.ends_with(".tmp"));
            if is_stale && fs::remove_file(&path).is_ok() {
                removed_temp_files.push(path);
            }
        }
    }
    removed_temp_files.sort();
    Ok(PmGcReport {
        removed_temp_files,
        owners: state.owners.len(),
        lock_owners: lock.owners.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        commands: Mutex<Vec<PmCommand>>,
        verify_missing: Vec<String>,
        fail_step: Option<String>,
    }

    impl FakeRunner {
        fn with_missing(missing: &[&str]) -> Self {
            Self {
                verify_missing: missing.iter().map(|item| (*item).to_owned()).collect(),
                ..Self::default()
            }
        }

        fn commands(&self) -> Vec<PmCommand> {
            self.commands.lock().unwrap().clone()
        }
    }

    impl PmRunner for FakeRunner {
        fn run(&self, command: &PmCommand) -> Result<PmCommandOutput, PmError> {
            self.commands.lock().unwrap().push(command.clone());
            if command
                .args
                .iter()
                .any(|arg| arg.contains("HERMES_PM_VERIFY_JSON"))
            {
                let payload = json!({"missing": self.verify_missing, "present": []});
                return Ok(PmCommandOutput {
                    status: Some(0),
                    stdout: format!("{PM_VERIFY_SENTINEL}{payload}\n"),
                    stderr: String::new(),
                    success: true,
                });
            }
            if self
                .fail_step
                .as_ref()
                .is_some_and(|needle| command.args.iter().any(|arg| arg == needle))
            {
                return Ok(PmCommandOutput {
                    status: Some(1),
                    stdout: String::new(),
                    stderr: "simulated failure\n".to_owned(),
                    success: false,
                });
            }
            Ok(PmCommandOutput {
                status: Some(0),
                stdout: "ok\n".to_owned(),
                stderr: String::new(),
                success: true,
            })
        }
    }

    fn plugin_dir(temp: &tempfile::TempDir, manifest: &str, pyproject: Option<&str>) -> PathBuf {
        let dir = temp.path().join("plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plugin.yaml"), manifest).unwrap();
        if let Some(pyproject) = pyproject {
            fs::write(dir.join("pyproject.toml"), pyproject).unwrap();
        }
        dir
    }

    #[test]
    fn declaration_reads_manifest_and_pyproject_and_ignores_external() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies:\n  - 'alpha>=1,<2'\n  - 'beta==2'\n",
            None,
        );
        let decl = read_python_declaration(&dir).unwrap();
        assert_eq!(decl.requirements, ["alpha>=1,<2", "beta==2"]);
        assert!(!decl.external);
        assert!(decl.installs_packages());

        let dir = plugin_dir(
            &temp,
            "name: p\npython_runtime: external\npython_dependencies: ['alpha>=1,<2']\n",
            None,
        );
        let decl = read_python_declaration(&dir).unwrap();
        assert!(decl.external);
        assert!(decl.install_requirements().is_empty());

        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies: ['ignored>=1,<2']\n",
            Some(
                "[project]\nname='p'\nversion='1'\ndependencies=['gamma>=2,<3']\nrequires-python='>=3.10'\n",
            ),
        );
        let decl = read_python_declaration(&dir).unwrap();
        assert_eq!(decl.requirements, ["gamma>=2,<3"]);
        assert_eq!(decl.requires_python.as_deref(), Some(">=3.10"));
        assert!(!decl.pyproject_installs);
    }

    #[test]
    fn requirement_policy_rejects_urls_paths_options_and_accepts_markers() {
        for bad in [
            "",
            "-e .",
            "pkg @ https://example.invalid/pkg.whl",
            "git+https://example.invalid/repo.git",
            "pkg/with/slash",
            "pkg>=1;",
            "pkg>=1; extra == 'x",
            "bad\nspec",
        ] {
            assert!(
                validate_requirement_spec(bad).is_err(),
                "expected refusal for {bad:?}"
            );
        }
        let ok =
            validate_requirement_spec("demo_pkg[extra]>=1.2,<2; python_version >= '3.10'").unwrap();
        assert_eq!(ok.name, "demo-pkg");
        assert!(ok.has_upper_bound);
        assert!(ok.warnings.is_empty());
        let self_ref = validate_requirement_spec("hermes-agent[tools]>=1,<2").unwrap();
        assert_eq!(self_ref.name, "hermes-agent");
    }

    #[test]
    fn admission_reports_policy_errors_and_warnings() {
        let temp = tempfile::tempdir().unwrap();
        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies:\n  - 'alpha>=1'\n  - 'beta @ https://x.invalid/beta.whl'\n  - 'hermes-agent>=1,<2'\n",
            None,
        );
        let admission = admit_plugin("p", &dir).unwrap();
        assert!(!admission.admitted);
        assert!(
            admission
                .errors
                .iter()
                .any(|error| error.contains("direct URL"))
        );
        assert!(
            admission
                .warnings
                .iter()
                .any(|warning| warning.contains("no upper bound"))
        );
        assert_eq!(admission.ignored_self_references, ["hermes-agent>=1,<2"]);
        assert_eq!(admission.requirements, ["alpha>=1"]);
    }

    #[test]
    fn plan_install_is_deterministic_and_install_executes_with_gate() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies: ['alpha>=1,<2']\n",
            None,
        );
        let fake_python = temp.path().join("fake-python");
        let options = PmOptions {
            interpreter: Some(fake_python.clone()),
            ..PmOptions::default()
        };
        let (plan, admission) = plan_plugin_install(&profile, "p", &dir, &options).unwrap();
        assert!(admission.admitted);
        assert_eq!(plan.action, PmAction::Install);
        assert!(plan.needs_confirmation);
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].id, "install_requirements");
        assert!(plan.steps[0].args.contains(&"alpha>=1,<2".to_owned()));
        assert_eq!(plan.steps[1].id, "verify_requirements");

        let denied = PmOptions {
            interpreter: Some(fake_python.clone()),
            confirmed: false,
            ..PmOptions::default()
        };
        let runner = FakeRunner::default();
        let error = install_plugin_dependencies(&profile, "p", &dir, &denied, &runner).unwrap_err();
        assert!(matches!(error, PmError::ConfirmationRequired(_)), "{error}");
        assert!(runner.commands().is_empty());

        let offline = PmOptions {
            interpreter: Some(fake_python.clone()),
            confirmed: true,
            offline: true,
            allow_network: false,
            ..PmOptions::default()
        };
        let error =
            install_plugin_dependencies(&profile, "p", &dir, &offline, &runner).unwrap_err();
        assert!(matches!(error, PmError::NetworkDisabled(_)), "{error}");
        assert!(runner.commands().is_empty());

        let allowed = PmOptions {
            interpreter: Some(fake_python),
            confirmed: true,
            ..PmOptions::default()
        };
        let outcome = install_plugin_dependencies(&profile, "p", &dir, &allowed, &runner).unwrap();
        assert_eq!(
            outcome.executed_steps,
            ["install_requirements", "verify_requirements"]
        );
        let commands = runner.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].args[0..3], ["-m", "pip", "install"]);
        assert!(commands[0].env.contains_key("PIP_NO_INPUT"));
        assert_eq!(
            commands[0].env.get("HERMES_PM_OFFLINE").map(String::as_str),
            Some("0")
        );
        let state = read_state(&profile).unwrap();
        assert_eq!(state.owners["p"].requirements, ["alpha>=1,<2"]);
    }

    #[test]
    fn offline_plan_marks_install_step_and_env_and_verify_reports_missing() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            offline: true,
            allow_network: false,
            ..PmOptions::default()
        };
        let plan = plan_requirements(
            &profile,
            PmAction::Install,
            Some("p"),
            &["alpha>=1,<2".to_owned()],
            &options,
        )
        .unwrap();
        assert!(plan.needs_network);
        assert!(plan.steps[0].args.contains(&"--no-index".to_owned()));
        let env = env_for_plan(&profile, &options);
        assert_eq!(env.get("PIP_NO_INDEX").map(String::as_str), Some("1"));

        let runner = FakeRunner::with_missing(&["alpha>=1,<2"]);
        let error = verify_requirements_only(
            &profile,
            &["alpha>=1,<2".to_owned()],
            &PmOptions {
                interpreter: Some(PathBuf::from("fake-python")),
                ..PmOptions::default()
            },
            &runner,
        )
        .unwrap_err();
        assert!(error.to_string().contains("still missing"), "{error}");
    }

    #[test]
    fn remove_requires_confirmation_and_updates_state() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies: ['alpha>=1,<2']\n",
            None,
        );
        let runner = FakeRunner::default();
        let base = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            ..PmOptions::default()
        };
        install_plugin_dependencies(&profile, "p", &dir, &base, &runner).unwrap();
        let denied = PmOptions {
            confirmed: false,
            ..base.clone()
        };
        let error = remove_requirements(&profile, Some("p"), &[], &denied, &runner).unwrap_err();
        assert!(matches!(error, PmError::ConfirmationRequired(_)), "{error}");
        let outcome = remove_requirements(&profile, Some("p"), &[], &base, &runner).unwrap();
        assert_eq!(outcome.executed_steps, ["uninstall_requirements"]);
        assert!(read_state(&profile).unwrap().owners.is_empty());
    }

    #[test]
    fn safe_env_scrubs_ambient_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let ambient = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-secret".to_owned()),
            ("XDG_CACHE_HOME".to_owned(), "/tmp/cache".to_owned()),
        ]);
        let env = build_pm_env(temp.path(), &PmOptions::default(), &ambient);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert_eq!(
            env.get("XDG_CACHE_HOME").map(String::as_str),
            Some("/tmp/cache")
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert_eq!(
            env.get("HERMES_HOME").map(String::as_str),
            Some(temp.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn pyproject_package_installs_add_plugin_package_step() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = temp.path().join("pkg-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            "name: pkg-plugin\nversion: 1.0.0\n",
        )
        .unwrap();
        fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"demo-plugin\"\nversion = \"0.1.0\"\ndependencies = [\"alpha>=1,<2\"]\n\n[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n",
        )
        .unwrap();
        let options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            ..PmOptions::default()
        };
        let (plan, _) = plan_plugin_install(&profile, "pkg-plugin", &dir, &options).unwrap();
        let ids: Vec<&str> = plan.steps.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "install_requirements",
                "install_plugin_package",
                "verify_requirements"
            ]
        );
        let package_step = &plan.steps[1];
        assert!(package_step.args.contains(&"--no-deps".to_owned()));
        assert!(
            package_step
                .args
                .contains(&dir.to_string_lossy().into_owned())
        );
        assert!(plan.needs_confirmation);
        assert!(plan.needs_network);

        let runner = FakeRunner::default();
        let outcome =
            install_plugin_dependencies(&profile, "pkg-plugin", &dir, &options, &runner).unwrap();
        assert_eq!(
            outcome.executed_steps,
            [
                "install_requirements",
                "install_plugin_package",
                "verify_requirements"
            ]
        );
        assert_eq!(runner.commands().len(), 3);

        // A buildable package with no declared dependencies still needs consent and installs.
        fs::write(
            dir.join("pyproject.toml"),
            "[project]\nname = \"demo-plugin\"\nversion = \"0.1.0\"\n\n[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n",
        )
        .unwrap();
        let offline = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            offline: true,
            allow_network: false,
            ..PmOptions::default()
        };
        let (plan, _) = plan_plugin_install(&profile, "pkg-plugin", &dir, &offline).unwrap();
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].id, "install_plugin_package");
        assert!(!plan.no_op);
        assert!(!plan.needs_network);
        assert!(plan.steps[0].args.contains(&"--no-index".to_owned()));
        let runner = FakeRunner::default();
        install_plugin_dependencies(&profile, "pkg-plugin", &dir, &offline, &runner).unwrap();
        assert_eq!(runner.commands().len(), 1);
        let receipt = super::super::pm_receipt::latest_pm_receipt(&profile).unwrap();
        assert_eq!(receipt["action"], "install");
        assert_eq!(receipt["outcome"], "ok");
        assert_eq!(receipt["steps"][0]["name"], "install_plugin_package");
    }

    #[test]
    fn node_sidecar_uses_lockfile_command_and_scrubbed_env() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = temp.path().join("node-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("plugin.yaml"), "name: node-plugin\n").unwrap();
        fs::write(dir.join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
        let options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            ambient_env: Some(BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "sk-secret".to_owned()),
            ])),
            ..PmOptions::default()
        };
        let plan = plan_node_sidecar(&profile, &dir, &options).unwrap();
        assert_eq!(plan.id, "node_sidecar");
        assert_eq!(plan.args[0], "install");
        fs::write(dir.join("package-lock.json"), "{}\n").unwrap();
        let plan = plan_node_sidecar(&profile, &dir, &options).unwrap();
        assert_eq!(plan.args[0], "ci");
        assert!(plan.args.contains(&"--no-audit".to_owned()));
        assert!(plan.args.contains(&"--no-fund".to_owned()));

        let runner = FakeRunner::default();
        let denied = PmOptions {
            confirmed: false,
            ..options.clone()
        };
        let error = install_node_sidecar(&profile, &dir, &denied, &runner).unwrap_err();
        assert!(matches!(error, PmError::ConfirmationRequired(_)), "{error}");
        assert!(runner.commands().is_empty());

        let outcome = install_node_sidecar(&profile, &dir, &options, &runner)
            .unwrap()
            .unwrap();
        assert_eq!(outcome.action, PmAction::Node);
        assert_eq!(outcome.executed_steps, ["node_sidecar"]);
        let commands = runner.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].cwd, dir);
        assert_eq!(commands[0].args[0], "ci");
        assert_eq!(
            commands[0].env.get("NPM_CONFIG_CACHE"),
            Some(
                &pm_cache_dir(&profile)
                    .join("npm")
                    .to_string_lossy()
                    .into_owned()
            )
        );
        assert!(!commands[0].env.contains_key("OPENAI_API_KEY"));
        let receipt = super::super::pm_receipt::latest_pm_receipt(&profile).unwrap();
        assert_eq!(receipt["action"], "node");
        assert_eq!(receipt["outcome"], "ok");

        assert!(
            install_node_sidecar(&profile, &temp.path().join("empty"), &options, &runner)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn doctor_reports_state_lock_and_gc_cleans_temp_files() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = plugin_dir(
            &temp,
            "name: p\npython_dependencies: ['alpha>=1,<2']\n",
            None,
        );
        let fake_python = temp.path().join("fake-python");
        fs::write(&fake_python, "#!/bin/sh\n").unwrap();
        let options = PmOptions {
            interpreter: Some(fake_python),
            confirmed: true,
            ..PmOptions::default()
        };
        let runner = FakeRunner::default();
        install_plugin_dependencies(&profile, "p", &dir, &options, &runner).unwrap();
        let report = doctor_pm(&profile, &options);
        assert!(report.ok, "{report:?}");
        assert_eq!(report.owners, 1);
        assert_eq!(report.lock_owners, 1);
        assert!(report.state_present && report.lock_present);

        let temp_file = pm_root(&profile).join(".state.99.1.tmp");
        fs::write(&temp_file, "partial").unwrap();
        let report = doctor_pm(&profile, &options);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "stale_temp_file"),
            "{report:?}"
        );
        let denied = PmOptions {
            confirmed: false,
            ..options.clone()
        };
        assert!(matches!(
            gc_pm(&profile, &denied).unwrap_err(),
            PmError::ConfirmationRequired(_)
        ));
        let gc = gc_pm(&profile, &options).unwrap();
        assert_eq!(gc.removed_temp_files, vec![temp_file.clone()]);
        assert!(!temp_file.exists());
        assert_eq!(gc.owners, 1);

        // Tamper with the lock and state hash so doctor reports both failures.
        let mut lock = read_pm_lock(&profile).unwrap();
        lock.owners.get_mut("p").unwrap().requirements = vec!["tampered>=1".to_owned()];
        write_lock(&profile, &lock).unwrap();
        let mut state = read_state(&profile).unwrap();
        state.owners.get_mut("p").unwrap().requirements_hash = "bad".to_owned();
        let encoded = serde_json::to_vec_pretty(&state).unwrap();
        fs::write(pm_state_path(&profile), encoded).unwrap();
        let report = doctor_pm(&profile, &options);
        assert!(!report.ok);
        let codes: Vec<&str> = report
            .findings
            .iter()
            .map(|finding| finding.code.as_str())
            .collect();
        assert!(codes.contains(&"owner_hash_mismatch"), "{codes:?}");
        assert!(codes.contains(&"lock_state_mismatch"), "{codes:?}");

        fs::remove_file(pm_lock_path(&profile)).unwrap();
        let report = doctor_pm(&profile, &options);
        assert!(
            report
                .findings
                .iter()
                .any(|finding| finding.code == "lock_missing"),
            "{report:?}"
        );
    }

    #[test]
    fn python_specifier_check_handles_bounds() {
        assert!(python_version_satisfies(">=3.10,<3.13", "3.11.4"));
        assert!(!python_version_satisfies(">=3.10,<3.11", "3.11.4"));
        assert!(python_version_satisfies("~=3.11", "3.12.0"));
        assert!(python_version_satisfies("~=3.11.0", "3.11.9"));
        assert!(!python_version_satisfies("~=3.11.0", "3.12.0"));
        assert!(!python_version_satisfies("bogus", "3.11.0"));
    }

    #[test]
    fn plugin_package_uninstalls_on_remove_and_update_and_tracks_state() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let dir = temp.path().join("pkg-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plugin.yaml"),
            "name: pkg-plugin\nversion: 1.0.0\n",
        )
        .unwrap();
        let pyproject = |name: &str, installs: bool| {
            if installs {
                format!(
                    "[project]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n"
                )
            } else {
                format!("[project]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = []\n")
            }
        };
        fs::write(dir.join("pyproject.toml"), pyproject("demo-pkg", true)).unwrap();
        let options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            ..PmOptions::default()
        };
        let runner = FakeRunner::default();
        install_plugin_dependencies(&profile, "pkg-plugin", &dir, &options, &runner).unwrap();
        let state = read_state(&profile).unwrap();
        assert_eq!(
            state.owners["pkg-plugin"].plugin_package.as_deref(),
            Some("demo-pkg")
        );
        assert_eq!(
            read_pm_lock(&profile).unwrap().owners["pkg-plugin"]
                .plugin_package
                .as_deref(),
            Some("demo-pkg")
        );

        let remove_runner = FakeRunner::default();
        let outcome =
            remove_requirements(&profile, Some("pkg-plugin"), &[], &options, &remove_runner)
                .unwrap();
        assert_eq!(outcome.executed_steps, ["uninstall_plugin_package"]);
        let commands = remove_runner.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].args[0..3], ["-m", "pip", "uninstall"]);
        assert!(commands[0].args.contains(&"demo-pkg".to_owned()));
        assert!(read_state(&profile).unwrap().owners.is_empty());

        // Update that changes the authored package name installs the new package and uninstalls
        // the old distribution; dropping packaging uninstalls it and clears state.
        let runner = FakeRunner::default();
        install_plugin_dependencies(&profile, "pkg-plugin", &dir, &options, &runner).unwrap();
        fs::write(dir.join("pyproject.toml"), pyproject("demo-pkg-v2", true)).unwrap();
        let update_runner = FakeRunner::default();
        let outcome =
            update_plugin_dependencies(&profile, "pkg-plugin", &dir, &options, &update_runner)
                .unwrap();
        assert_eq!(
            outcome.executed_steps,
            ["install_plugin_package", "uninstall_plugin_package"]
        );
        let commands = update_runner.commands();
        assert!(
            commands
                .iter()
                .any(|command| command.args.contains(&"demo-pkg".to_owned())),
            "{commands:?}"
        );
        assert!(
            commands
                .iter()
                .any(|command| command.args.contains(&dir.to_string_lossy().into_owned())),
            "{commands:?}"
        );
        assert_eq!(
            read_state(&profile).unwrap().owners["pkg-plugin"]
                .plugin_package
                .as_deref(),
            Some("demo-pkg-v2")
        );

        fs::write(dir.join("pyproject.toml"), pyproject("demo-pkg-v2", false)).unwrap();
        let drop_runner = FakeRunner::default();
        let outcome =
            update_plugin_dependencies(&profile, "pkg-plugin", &dir, &options, &drop_runner)
                .unwrap();
        assert_eq!(outcome.executed_steps, ["uninstall_plugin_package"]);
        let state = read_state(&profile).unwrap();
        assert!(
            state.owners["pkg-plugin"].plugin_package.is_none(),
            "{state:?}"
        );
    }

    #[test]
    fn mirror_policy_forwards_validated_index_knobs_and_release_age_cutoff() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        let ambient = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            (
                "PIP_INDEX_URL".to_owned(),
                "https://mirror.example/simple".to_owned(),
            ),
            (
                "PIP_EXTRA_INDEX_URL".to_owned(),
                "https://extra.example/simple".to_owned(),
            ),
            ("PIP_TRUSTED_HOST".to_owned(), "mirror.example".to_owned()),
            ("PIP_CERT".to_owned(), "/etc/ssl/mirror.pem".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-secret".to_owned()),
            (
                "NPM_CONFIG_REGISTRY".to_owned(),
                "https://npm.example/".to_owned(),
            ),
        ]);
        let env = build_pm_env(&profile, &PmOptions::default(), &ambient);
        assert_eq!(
            env.get("PIP_INDEX_URL").map(String::as_str),
            Some("https://mirror.example/simple")
        );
        assert_eq!(
            env.get("PIP_EXTRA_INDEX_URL").map(String::as_str),
            Some("https://extra.example/simple")
        );
        assert_eq!(
            env.get("PIP_TRUSTED_HOST").map(String::as_str),
            Some("mirror.example")
        );
        assert_eq!(
            env.get("PIP_CERT").map(String::as_str),
            Some("/etc/ssl/mirror.pem")
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
        // `UV_INDEX_URL` bridges to pip when no pip index is set; invalid schemes are refused.
        let bridged = build_pm_env(
            &profile,
            &PmOptions::default(),
            &BTreeMap::from([(
                "UV_INDEX_URL".to_owned(),
                "https://uv-mirror.example/simple".to_owned(),
            )]),
        );
        assert_eq!(
            bridged.get("PIP_INDEX_URL").map(String::as_str),
            Some("https://uv-mirror.example/simple")
        );
        let refused = build_pm_env(
            &profile,
            &PmOptions::default(),
            &BTreeMap::from([("PIP_INDEX_URL".to_owned(), "file:///etc/passwd".to_owned())]),
        );
        assert!(!refused.contains_key("PIP_INDEX_URL"));
        let offline = build_pm_env(
            &profile,
            &PmOptions {
                offline: true,
                allow_network: false,
                ..PmOptions::default()
            },
            &ambient,
        );
        assert_eq!(offline.get("PIP_NO_INDEX").map(String::as_str), Some("1"));

        let options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            ..PmOptions::default()
        }
        .with_release_age_days(Some(14))
        .with_clock(1_700_000_000);
        let cutoff = DateTime::<Utc>::from_timestamp(1_700_000_000 - 14 * 86_400, 0)
            .unwrap()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        assert_eq!(
            options.release_age_cutoff().as_deref(),
            Some(cutoff.as_str())
        );
        let plan = plan_requirements(
            &profile,
            PmAction::Install,
            Some("p"),
            &["demo>=1,<2".to_owned()],
            &options,
        )
        .unwrap();
        assert!(
            plan.steps[0]
                .args
                .contains(&format!("--uploaded-prior-to={cutoff}")),
            "{:?}",
            plan.steps[0].args
        );
        assert!(
            PmOptions::default()
                .with_release_age_days(Some(0))
                .release_age_cutoff()
                .is_none()
        );

        let node_options = PmOptions {
            interpreter: Some(PathBuf::from("fake-python")),
            confirmed: true,
            ambient_env: Some(ambient),
            ..PmOptions::default()
        };
        let dir = temp.path().join("node-plugin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), "{\"name\":\"demo\"}\n").unwrap();
        let runner = FakeRunner::default();
        install_node_sidecar(&profile, &dir, &node_options, &runner)
            .unwrap()
            .unwrap();
        let commands = runner.commands();
        assert_eq!(
            commands[0]
                .env
                .get("NPM_CONFIG_REGISTRY")
                .map(String::as_str),
            Some("https://npm.example/")
        );
        assert!(!commands[0].env.contains_key("OPENAI_API_KEY"));
    }
}
