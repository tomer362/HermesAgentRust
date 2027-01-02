//! `hermes plugins doctor` — runtime-backed plugin diagnostics.
//!
//! Resolves an explicit plugin directory, category directory or installed plugin id, stages a
//! copy under a throwaway `HERMES_HOME`, runs the admission validation checks plus v2
//! manifest/hook/dependency warnings, and executes the plugin's import + `register(ctx)` (or
//! model-provider import-time registration) in the subprocess capability probe with sockets
//! blocked. Reports the `Plugin Doctor:` summary and the actually registered tools/hooks/providers.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use crate::plugin_probe::{
    ProbeRecord, run_capability_probe_in_home, stage_plugin, unsatisfied_python_requirements,
};
use crate::plugin_scan::scan_plugin;
use crate::plugin_store::{manifest_file, parse_manifest_file};
use crate::plugin_validate::{HOOKS, validate_dir_static};

const MANIFEST_NAMES: [&str; 3] = ["plugin.yaml", "plugin.yml", "plugin.json"];
const STAGING_SKIPPED_DIRS: [&str; 3] = [".git", "__pycache__", ".pytest_cache"];
const CORE_PLATFORMS: [&str; 20] = [
    "bluebubbles",
    "buzz",
    "discord",
    "email",
    "google_chat",
    "irc",
    "line",
    "matrix",
    "mattermost",
    "ntfy",
    "photon",
    "raft",
    "signal",
    "simplex",
    "slack",
    "sms",
    "teams",
    "telegram",
    "whatsapp",
    "whatsapp_cloud",
];

fn has_manifest(path: &Path) -> bool {
    MANIFEST_NAMES
        .iter()
        .any(|name| path.join(name).exists() || path.join(name).is_symlink())
}

fn candidate_dirs(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|child| child.is_dir() && !child.is_symlink())
        .filter(|child| {
            child
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    !STAGING_SKIPPED_DIRS.contains(&name)
                        && !(name.starts_with("__") && name.ends_with("__"))
                        && !name.starts_with(".install-")
                        && !name.starts_with(".update-")
                        && !matches!(
                            name,
                            ".claude-plugin"
                                | ".codex-plugin"
                                | ".cursor-plugin"
                                | ".devin-plugin"
                                | ".kimi-plugin"
                        )
                })
        })
        .collect();
    out.sort();
    out
}

fn category_plugins(path: &Path) -> Vec<PathBuf> {
    let children = candidate_dirs(path);
    if !children.is_empty() && children.iter().all(|child| has_manifest(child)) {
        children
    } else {
        Vec::new()
    }
}

fn holds_plugin(path: &Path) -> bool {
    path.is_dir() && (has_manifest(path) || !category_plugins(path).is_empty())
}

fn is_plugin_id(raw: &str) -> bool {
    if raw.is_empty() || Path::new(raw).is_absolute() {
        return false;
    }
    Path::new(raw).components().all(|component| {
        !matches!(
            component,
            std::path::Component::CurDir | std::path::Component::ParentDir
        )
    })
}

fn expand_home(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_plugin_path(root: &Path, target: &str) -> std::result::Result<PathBuf, String> {
    let raw = if target.trim().is_empty() {
        "."
    } else {
        target
    };
    let direct = expand_home(raw);
    if direct.is_dir() && holds_plugin(&direct) {
        return fs::canonicalize(&direct).map_err(|error| error.to_string());
    }
    if is_plugin_id(raw) && direct.is_dir() && direct.join("plugin.yaml").is_file() {
        // An explicit relative directory with a manifest is a valid direct target.
    } else if is_plugin_id(raw) {
        let mut candidates = vec![root.join("plugins").join(raw)];
        candidates.push(Path::new(".hermes").join("plugins").join(raw));
        for candidate in candidates {
            if holds_plugin(&candidate) {
                return fs::canonicalize(&candidate).map_err(|error| error.to_string());
            }
        }
    }
    if direct.is_dir() {
        let nested = candidate_dirs(&direct)
            .into_iter()
            .filter(|child| has_manifest(child))
            .map(|child| {
                let name = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default();
                if raw == "." {
                    Path::new(".").join(name).to_string_lossy().into_owned()
                } else {
                    Path::new(raw).join(name).to_string_lossy().into_owned()
                }
            })
            .collect::<Vec<_>>();
        let hint = if nested.is_empty() {
            "Point Doctor at a plugin directory.".to_owned()
        } else {
            format!(
                "Point Doctor at a plugin directory inside it: {}.",
                nested.join(", ")
            )
        };
        return Err(format!(
            "{} holds no plugin manifest ({}), and {raw:?} is not an installed plugin id. {hint}",
            fs::canonicalize(&direct)
                .unwrap_or(direct.clone())
                .display(),
            MANIFEST_NAMES.join(", ")
        ));
    }
    Err(format!(
        "Plugin {raw:?} was not found as a path or installed plugin id"
    ))
}

fn manifest_kind(manifest: &Value) -> String {
    manifest
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .unwrap_or("standalone")
        .to_owned()
}

fn valid_python_runtime(manifest: &Value) -> bool {
    manifest
        .get("python_runtime")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|runtime| runtime.eq_ignore_ascii_case("external"))
}

/// Effective Python requirements mirroring upstream `read_python_declaration`: an authored
/// `[project]` pyproject owns packaging; otherwise manifest `pip_dependencies` /
/// `python_dependencies` apply. `python_runtime: external` installs nothing.
fn declared_python_requirements(
    manifest: &Value,
    dir: &Path,
    errors: &mut Vec<String>,
) -> Vec<String> {
    let pyproject = dir.join("pyproject.toml");
    let mut project_owned: Option<Vec<String>> = None;
    match fs::read_to_string(&pyproject) {
        Ok(text) => {
            let text = text.trim_start_matches('\u{feff}');
            if !text.contains("GENERATED by pm") {
                match text.parse::<toml::Table>() {
                    Err(error) => errors.push(format!("Invalid pyproject.toml: {error}")),
                    Ok(document) => {
                        if let Some(project) =
                            document.get("project").and_then(toml::Value::as_table)
                        {
                            let mut specs = Vec::new();
                            let mut valid = true;
                            if let Some(deps) = project.get("dependencies") {
                                if let Some(items) = deps.as_array() {
                                    for item in items {
                                        match item.as_str() {
                                            Some(spec) => specs.push(spec.to_owned()),
                                            None => valid = false,
                                        }
                                    }
                                } else {
                                    valid = false;
                                }
                            }
                            if let Some(requires_python) = project.get("requires-python")
                                && requires_python.as_str().is_none()
                            {
                                valid = false;
                            }
                            if valid {
                                project_owned = Some(specs);
                            } else {
                                errors.push(format!(
                                    "Cannot read plugin Python requirements: invalid project.dependencies: {}",
                                    pyproject.display()
                                ));
                            }
                        }
                    }
                }
            }
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            errors.push("Cannot read plugin Python requirements: pyproject.toml".to_owned());
        }
        Err(_) => {}
    }
    let requirements = if let Some(specs) = project_owned {
        specs
    } else {
        let mut specs = Vec::new();
        for key in ["pip_dependencies", "python_dependencies"] {
            match manifest.get(key) {
                None | Some(Value::Null) => {}
                Some(Value::Array(items)) => {
                    let mut valid = true;
                    for item in items {
                        match item.as_str() {
                            Some(spec) => specs.push(spec.to_owned()),
                            None => valid = false,
                        }
                    }
                    if !valid {
                        errors.push(format!(
                            "Cannot read plugin Python requirements: invalid {key} in manifest"
                        ));
                    }
                }
                Some(_) => errors.push(format!(
                    "Cannot read plugin Python requirements: invalid {key} in manifest"
                )),
            }
        }
        specs
    };
    let mut deduped = Vec::new();
    for spec in requirements {
        if !deduped.contains(&spec) {
            deduped.push(spec);
        }
    }
    if valid_python_runtime(manifest) {
        return Vec::new();
    }
    deduped
}

fn check_manifest_v2(
    manifest: &Value,
    dir: &Path,
    root: &Path,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    if let Some(raw) = manifest.get("api_version").filter(|value| !value.is_null()) {
        match raw.as_i64() {
            Some(version) if version >= 1 => {}
            Some(version) => warnings.push(format!(
                "api_version {version} is not a valid API generation (>= 1)"
            )),
            None => warnings.push("api_version is not an integer".to_owned()),
        }
    }
    if let Some(deps) = manifest.get("requires_plugins").and_then(Value::as_array) {
        for dep in deps {
            let map = dep.as_object();
            let dep_id = map
                .and_then(|map| map.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty());
            let Some(dep_id) = dep_id else {
                warnings.push(format!("requires_plugins entry {dep} has no plugin id"));
                continue;
            };
            if let Some(version_range) = map
                .and_then(|map| map.get("version_range"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|range| !range.is_empty())
            {
                warnings.push(format!(
                    "requires plugin {dep_id:?} ({version_range}) — version ranges are advisory; a missing dependency logs a warning at load"
                ));
            }
        }
    }
    if let Some(schema) = manifest.get("config_schema").and_then(Value::as_object) {
        const TYPES: [&str; 13] = [
            "str", "string", "int", "integer", "float", "number", "bool", "boolean", "list",
            "array", "dict", "object", "secret",
        ];
        for (key, spec) in schema {
            if let Some(kind) = spec.get("type").and_then(Value::as_str)
                && !TYPES.contains(&kind.to_ascii_lowercase().as_str())
            {
                warnings.push(format!(
                    "config_schema key {key:?} declares unknown type {kind:?}"
                ));
            }
        }
    }
    if let Some(deps) = manifest
        .get("python_dependencies")
        .and_then(Value::as_array)
    {
        for dep in deps.iter().filter_map(Value::as_str) {
            if !dep.contains('<') && !dep.contains("==") && !dep.contains("~=") {
                warnings.push(format!(
                    "python_dependencies entry {dep:?} has no upper bound — pin an upper bound (e.g. 'pkg>=1.0,<2') per the dependency policy"
                ));
            }
        }
    }
    let requirements = declared_python_requirements(manifest, dir, errors);
    if !requirements.is_empty() {
        let declaration = hermes_tools::plugins::pm::PythonDeclaration {
            requirements: requirements.clone(),
            requires_python: None,
            pyproject: None,
            pyproject_installs: false,
            external: valid_python_runtime(manifest),
            package_name: None,
        };
        let plugin_name = manifest.get("name").and_then(Value::as_str);
        let admission =
            hermes_tools::plugins::pm::admit_requirements(plugin_name, &declaration, None);
        for warning in admission.warnings {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
        for error in admission.errors {
            let message = format!("Python dependency admission refused: {error}");
            if !errors.contains(&message) {
                errors.push(message);
            }
        }
        match unsatisfied_python_requirements(Some(root), &requirements) {
            Ok(missing) if !missing.is_empty() => errors.push(format!(
                "Unsatisfied Python requirements in this runtime: {} — install and enable the plugin with hermes plugins. For an enabled plugin, run hermes pm repair, then restart Hermes.",
                missing.join(", ")
            )),
            Ok(_) => {}
            Err(error) => errors.push(format!(
                "Could not check plugin Python requirements: {error}"
            )),
        }
    }
}

fn check_desktop_stale_copy(root: &Path, dir: &Path, warnings: &mut Vec<String>) {
    let source_dir: PathBuf = if dir.join("desktop/plugin.js").is_file() {
        dir.join("desktop")
    } else if dir.join("plugin.js").is_file() && dir.join("dashboard").is_dir() {
        dir.to_path_buf()
    } else {
        return;
    };
    let source = source_dir.join("plugin.js");
    let Ok(source_bytes) = fs::read(&source) else {
        return;
    };
    let app_root = root.join("desktop-plugins");
    let Ok(entries) = fs::read_dir(&app_root) else {
        return;
    };
    for entry in entries.flatten() {
        let copy_dir = entry.path();
        let marker_path = copy_dir.join(".hermes-package.json");
        let Ok(marker_text) = fs::read_to_string(&marker_path) else {
            continue;
        };
        let Ok(marker) = serde_json::from_str::<Value>(&marker_text) else {
            continue;
        };
        let Some(marker_source) = marker.get("source").and_then(Value::as_str) else {
            continue;
        };
        let same = fs::canonicalize(marker_source).ok()
            == fs::canonicalize(source_dir.parent().unwrap_or(dir)).ok();
        if !same {
            continue;
        }
        if let Ok(copy_bytes) = fs::read(copy_dir.join("plugin.js"))
            && copy_bytes == source_bytes
        {
            return;
        }
        warnings.push(format!(
            "Desktop runs a stale copy of {} ({}); refresh it from the Desktop app or restart it.",
            source.strip_prefix(dir).unwrap_or(&source).display(),
            copy_dir.display()
        ));
        return;
    }
}

fn manifest_string_list(manifest: &Value, key: &str) -> Vec<String> {
    manifest
        .get(key)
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

fn report_probe(
    manifest: &Value,
    recorded: &ProbeRecord,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    for callback in &recorded.hook_callbacks {
        if !HOOKS.contains(&callback.hook.as_str()) {
            let message = format!("registered unknown hook '{}'", callback.hook);
            if !errors.contains(&message) {
                errors.push(message);
            }
        }
        if !callback.accepts_kwargs {
            errors.push(format!(
                "hook callback '{}' for '{}' must accept **kwargs for forward compatibility",
                callback.name, callback.hook
            ));
        }
    }
    for hook in &recorded.hooks {
        if !HOOKS.contains(&hook.as_str()) {
            let message = format!("registered unknown hook '{hook}'");
            if !errors.contains(&message) {
                errors.push(message);
            }
        }
    }
    let declared_hooks = manifest_string_list(manifest, "provides_hooks");
    let declared_tools = manifest_string_list(manifest, "provides_tools");
    for kind in [
        ("hook", declared_hooks.as_slice(), recorded.hooks.as_slice()),
        ("tool", declared_tools.as_slice(), recorded.tools.as_slice()),
        (
            "middleware",
            manifest_string_list(manifest, "provides_middleware").as_slice(),
            recorded.middleware.as_slice(),
        ),
    ] {
        let (label, declared, registered) = kind;
        for name in declared {
            if !registered.iter().any(|item| item == name) {
                warnings.push(format!(
                    "manifest declares {label} {name:?} but registration did not add it"
                ));
            }
        }
        for name in registered {
            if !declared.iter().any(|item| item == name) {
                warnings.push(format!(
                    "registration adds {label} {name:?} not listed in provides_{label}s"
                ));
            }
        }
    }
    for name in &recorded.trusted_inbound {
        if CORE_PLATFORMS.contains(&name.as_str()) {
            errors.push(format!(
                "platform '{name}' ships with core; trusted_inbound is refused for it"
            ));
        } else {
            warnings.push(format!(
                "platform '{name}' is trusted_inbound: its events skip user allowlists and pairing"
            ));
        }
    }
    for name in &recorded.tools {
        if hermes_tools::plugins::is_builtin_tool_name(name) {
            let message = format!("tool name(s) collide with built-in tools: {name}");
            if !errors
                .iter()
                .any(|error| error.contains(&format!("built-in tools: {name}")))
            {
                errors.push(message);
            }
        }
    }
}

/// Print the doctor report for `target` and return whether it passed.
#[allow(dead_code)]
pub(crate) fn doctor(root: &Path, target: &str, ci: bool) -> Result<bool> {
    doctor_with_options(root, target, ci, false, false)
}

/// Doctor with explicit Python dependency preparation (`--install-deps` / `--yes-deps`).
pub(crate) fn doctor_with_options(
    root: &Path,
    target: &str,
    ci: bool,
    install_deps: bool,
    yes_deps: bool,
) -> Result<bool> {
    let path = match resolve_plugin_path(root, target) {
        Ok(path) => path,
        Err(message) => {
            println!("Plugin Doctor: {}", expand_home(target).display());
            println!("  ERROR: {message}");
            println!("  registrations: 0 tool(s), 0 hook(s)");
            return Ok(!ci);
        }
    };
    println!("Plugin Doctor: {}", path.display());
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let category = manifest_file(&path).is_none();
    let check_dir = if category {
        let members = category_plugins(&path);
        if members.len() > 1 {
            let names = members
                .iter()
                .map(|member| {
                    member
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            println!(
                "  ERROR: {} holds {} plugins ({}); point Doctor at one of them",
                path.display(),
                members.len(),
                names.join(", ")
            );
            println!("  registrations: 0 tool(s), 0 hook(s)");
            return Ok(!ci);
        }
        members.into_iter().next().unwrap_or_else(|| path.clone())
    } else {
        path.clone()
    };
    let manifest = manifest_file(&check_dir).and_then(|file| parse_manifest_file(&file).ok());
    if let Some(manifest) = &manifest {
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("(no name)");
        let version = manifest
            .get("version")
            .and_then(Value::as_str)
            .filter(|version| !version.trim().is_empty())
            .unwrap_or("(no version)");
        println!("  manifest: {name} {version} ({})", manifest_kind(manifest));
    }
    let report = validate_dir_static(&check_dir);
    for (name, ok, detail) in &report.checks {
        if !ok {
            if name == "manifest fields" {
                warnings.push(format!("{name}: {detail}"));
            } else {
                errors.push(format!("{name}: {detail}"));
            }
        }
    }
    warnings.extend(report.warnings.iter().cloned());
    if (install_deps || yes_deps)
        && let Some(manifest) = &manifest
    {
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                check_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("plugin")
                    .to_owned()
            });
        match crate::plugin_pm::install_deps_for_doctor(
            root,
            &name,
            &check_dir,
            crate::plugin_pm::interactive(),
            yes_deps,
        ) {
            Ok(outcome) => {
                for warning in &outcome.warnings {
                    if !warnings.contains(warning) {
                        warnings.push(warning.clone());
                    }
                }
                if !outcome.no_op {
                    println!(
                        "  python dependencies: prepared ({} step(s))",
                        outcome.executed_steps.len()
                    );
                }
            }
            Err(error) => errors.push(format!("Python dependency install failed: {error:#}")),
        }
    }
    if let Some(manifest) = &manifest {
        if let Some(raw) = manifest.get("manifest_version").and_then(Value::as_i64)
            && raw > crate::plugin_store::SUPPORTED_MANIFEST_VERSION
        {
            warnings.push(format!(
                "manifest_version {raw} is newer than this Hermes supports ({}); unknown fields are ignored",
                crate::plugin_store::SUPPORTED_MANIFEST_VERSION
            ));
        }
        check_manifest_v2(manifest, &check_dir, root, &mut errors, &mut warnings);
        for key in ["provides_tools", "provides_hooks"] {
            if let Some(value) = manifest.get(key)
                && !value.is_array()
            {
                errors.push(format!("{key} must be a list"));
            }
        }
    }
    let scan = scan_plugin(&check_dir);
    if scan.is_dangerous() {
        errors.push(format!(
            "security scan: dangerous verdict ({})",
            scan.findings.len()
        ));
    } else if scan.verdict == "caution" {
        warnings.push(format!(
            "security scan caution: {} finding(s)",
            scan.findings.len()
        ));
    }
    check_desktop_stale_copy(root, &check_dir, &mut warnings);

    let mut registered_tools = 0usize;
    let mut registered_hooks = 0usize;
    let mut registered_providers: Vec<String> = Vec::new();
    let init_file = check_dir.join("__init__.py");
    let init_empty = fs::read_to_string(&init_file)
        .map(|text| text.trim().is_empty())
        .unwrap_or(false);
    if init_file.is_file() && !init_empty {
        let staged = if category {
            let category_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned);
            stage_plugin(&check_dir, category_name.as_deref())
        } else {
            stage_plugin(&check_dir, None)
        };
        match staged {
            Err(error) => errors.push(error),
            Ok(staged) => {
                let kind = manifest.as_ref().map(manifest_kind).unwrap_or_default();
                let manifest_value = manifest.clone().unwrap_or_else(|| serde_json::json!({}));
                match run_capability_probe_in_home(
                    &staged.path,
                    &kind,
                    &manifest_value,
                    Some(&staged.home),
                    Some(root),
                ) {
                    Err(error) => errors.push(error),
                    Ok(recorded) => {
                        registered_tools = recorded.tools.len();
                        registered_hooks = recorded.hooks.len();
                        registered_providers = recorded.providers.clone();
                        if let Some(manifest) = &manifest {
                            report_probe(manifest, &recorded, &mut warnings, &mut errors);
                        }
                    }
                }
            }
        }
    } else if !init_file.is_file() {
        warnings.push(
            "no __init__.py — runtime import/registration probe skipped (manifest-only plugin)"
                .to_owned(),
        );
    }
    for warning in &warnings {
        println!("  WARN: {warning}");
    }
    for error in &errors {
        println!("  ERROR: {error}");
    }
    let ok = errors.is_empty();
    if ok {
        println!(
            "  OK: static runtime discovery, manifest parsing, import and registration passed"
        );
    }
    let provider_suffix = if registered_providers.is_empty() {
        String::new()
    } else {
        format!(", provider(s): {}", registered_providers.join(", "))
    };
    println!(
        "  registrations: {registered_tools} tool(s), {registered_hooks} hook(s){provider_suffix}"
    );
    Ok(ok || !ci)
}
