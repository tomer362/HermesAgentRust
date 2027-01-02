//! CLI wiring for plugin Python dependency admission and the bounded PM.
//!
//! Shared by `plugins install`, `plugins update`, `plugins doctor` and the `hermes pm` command.
//! Consent is fail-closed: non-interactive callers must pass `--yes-deps` (or `--yes` for explicit
//! `hermes pm install`), and admission refuses direct URLs/paths/editable specs before any
//! subprocess runs.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

use anyhow::{Result, bail};
use hermes_tools::plugins::pm::{
    self, PmOptions, PmState, ProcessPmRunner, PythonDeclaration, read_python_declaration,
};

pub(crate) fn offline_requested(explicit: bool) -> bool {
    explicit
        || std::env::var("HERMES_PM_OFFLINE")
            .ok()
            .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes"))
}

pub(crate) fn default_runner() -> ProcessPmRunner {
    ProcessPmRunner::default()
}

#[derive(Clone, Debug)]
pub(crate) enum DependencyGate {
    Ready {
        installed: Vec<String>,
        warnings: Vec<String>,
    },
    Skipped {
        reason: String,
        warnings: Vec<String>,
    },
}

pub(crate) fn ask_yes(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }
}

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
    }
}

fn declaration_or_error(name: &str, plugin_dir: &Path) -> Result<PythonDeclaration, String> {
    match read_python_declaration(plugin_dir) {
        Ok(declaration) => Ok(declaration),
        Err(error) => Err(format!(
            "invalid Python dependency declaration for '{name}': {error}"
        )),
    }
}

/// Consent + admission gate for `plugins install`. Never installs without consent; returns
/// `Skipped` so the caller keeps the plugin installed but disabled.
pub(crate) fn prepare_install_dependencies(
    root: &Path,
    name: &str,
    plugin_dir: &Path,
    yes_deps: bool,
    yes_node: bool,
    interactive: bool,
) -> Result<DependencyGate> {
    let declaration = match declaration_or_error(name, plugin_dir) {
        Ok(declaration) => declaration,
        Err(reason) => {
            return Ok(DependencyGate::Skipped {
                reason,
                warnings: Vec::new(),
            });
        }
    };
    let mut node_warnings = Vec::new();
    if pm::node_sidecar_present(plugin_dir) {
        let install_node = if yes_node {
            true
        } else if interactive {
            println!("\n{name} declares Node dependencies (package.json).");
            ask_yes("  Install them into the plugin's own node_modules now? [y/N]: ")
        } else {
            false
        };
        if install_node {
            let options = PmOptions::gated(true, offline_requested(false) || config_offline(root))
                .with_env_timeout();
            let runner = default_runner();
            match pm::install_node_sidecar(root, plugin_dir, &options, &runner) {
                Ok(Some(outcome)) => {
                    println!(
                        "\u{2713} Node dependencies installed for {name}: {}",
                        outcome.executed_steps.join(", ")
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    let warning = format!("Node dependencies for {name}: {error}");
                    eprintln!("warning: {warning}");
                    node_warnings.push(warning);
                }
            }
        }
    }
    let admission = pm::admit_requirements(Some(name), &declaration, None);
    let mut warnings = admission.warnings.clone();
    warnings.extend(node_warnings.clone());
    if !admission.admitted {
        return Ok(DependencyGate::Skipped {
            reason: format!(
                "Python dependency admission refused: {}",
                admission.errors.join("; ")
            ),
            warnings,
        });
    }
    if admission.requirements.is_empty() && !declaration.installs_packages() {
        return Ok(DependencyGate::Ready {
            installed: Vec::new(),
            warnings,
        });
    }
    if !yes_deps && !interactive {
        return Ok(DependencyGate::Skipped {
            reason: "dependency install skipped (non-interactive)".to_owned(),
            warnings,
        });
    }
    if !yes_deps {
        println!("\n{name} declares Python dependencies:");
        if admission.requirements.is_empty() {
            println!("  - (declared in its pyproject.toml)");
        } else {
            for requirement in &admission.requirements {
                println!("  - {requirement}");
            }
        }
        if !ask_yes("  Prepare these with Hermes through PM now? [y/N]: ") {
            return Ok(DependencyGate::Skipped {
                reason: "dependency install declined".to_owned(),
                warnings,
            });
        }
    }
    let options =
        PmOptions::gated(true, offline_requested(false) || config_offline(root)).with_env_timeout();
    let runner = default_runner();
    let outcome = match pm::install_plugin_dependencies(root, name, plugin_dir, &options, &runner) {
        Ok(outcome) => outcome,
        Err(error) => return Err(anyhow::anyhow!("{error}")),
    };
    print_warnings(&outcome.warnings);
    println!(
        "\u{2713} Python dependencies admitted for {name}: {}",
        if outcome.requirements.is_empty() {
            "(declared in pyproject.toml)".to_owned()
        } else {
            outcome.requirements.join(", ")
        }
    );
    Ok(DependencyGate::Ready {
        installed: outcome.requirements,
        warnings,
    })
}

fn recorded_requirements(root: &Path, owner: &str) -> Vec<String> {
    let Ok(text) = fs::read_to_string(pm::pm_state_path(root)) else {
        return Vec::new();
    };
    let Ok(state) = serde_json::from_str::<PmState>(&text) else {
        return Vec::new();
    };
    state
        .owners
        .get(owner)
        .map(|entry| entry.requirements.clone())
        .unwrap_or_default()
}

/// Dependency admission after `plugins update`: installs newly declared/changed requirements when
/// consented; otherwise keeps the plugin installed but disabled with a clear reason. Returns an
/// error when an explicitly requested (`--yes-deps`) install fails or admission refuses.
pub(crate) fn admit_after_update(
    root: &Path,
    name: &str,
    interactive: bool,
    yes_deps: bool,
) -> Result<()> {
    let Some((_dir_name, plugin_dir, _manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, name)
    else {
        return Ok(());
    };
    let declaration = match declaration_or_error(name, &plugin_dir) {
        Ok(declaration) => declaration,
        Err(reason) => {
            crate::plugins_cmd::disable(root, name).ok();
            eprintln!("warning: {reason}; plugin '{name}' was disabled.");
            if yes_deps {
                bail!("{reason}");
            }
            return Ok(());
        }
    };
    let admission = pm::admit_requirements(Some(name), &declaration, None);
    if !admission.admitted {
        let reason = format!(
            "Python dependency admission refused: {}",
            admission.errors.join("; ")
        );
        crate::plugins_cmd::disable(root, name).ok();
        eprintln!("warning: {reason}; plugin '{name}' was disabled.");
        if yes_deps {
            bail!("{reason}");
        }
        return Ok(());
    }
    if admission.requirements.is_empty() && !declaration.installs_packages() {
        return Ok(());
    }
    if recorded_requirements(root, name) == admission.requirements
        && !declaration.installs_packages()
    {
        return Ok(());
    }
    if !yes_deps && !interactive {
        crate::plugins_cmd::disable(root, name).ok();
        eprintln!(
            "warning: plugin '{name}' updated with new Python dependencies ({}); re-run with --yes-deps or enable it interactively. The plugin was disabled.",
            admission.requirements.join(", ")
        );
        return Ok(());
    }
    if !yes_deps {
        println!("\n{name} declares new Python dependencies:");
        if admission.requirements.is_empty() {
            println!("  - (declared in its pyproject.toml)");
        } else {
            for requirement in &admission.requirements {
                println!("  - {requirement}");
            }
        }
        if !ask_yes("  Prepare these with Hermes through PM now? [y/N]: ") {
            crate::plugins_cmd::disable(root, name).ok();
            eprintln!("warning: Python dependency install declined; plugin '{name}' was disabled.");
            return Ok(());
        }
    }
    let options =
        PmOptions::gated(true, offline_requested(false) || config_offline(root)).with_env_timeout();
    let runner = default_runner();
    match pm::install_plugin_dependencies(root, name, &plugin_dir, &options, &runner) {
        Ok(outcome) => {
            print_warnings(&outcome.warnings);
            println!(
                "\u{2713} Python dependencies admitted for {name}: {}",
                outcome.requirements.join(", ")
            );
            Ok(())
        }
        Err(error) => {
            crate::plugins_cmd::disable(root, name).ok();
            Err(anyhow::anyhow!("{error}; plugin '{name}' was disabled."))
        }
    }
}

/// Explicit install of one plugin directory's Python dependencies for `plugins doctor
/// --install-deps` / `--yes-deps`.
pub(crate) fn install_deps_for_doctor(
    root: &Path,
    name: &str,
    plugin_dir: &Path,
    interactive: bool,
    yes_deps: bool,
) -> Result<pm::PmOutcome> {
    let declaration =
        declaration_or_error(name, plugin_dir).map_err(|reason| anyhow::anyhow!(reason))?;
    let admission = pm::admit_requirements(Some(name), &declaration, None);
    if !admission.admitted {
        bail!(
            "Python dependency admission refused for '{name}': {}",
            admission.errors.join("; ")
        );
    }
    if admission.requirements.is_empty() && !declaration.installs_packages() {
        return Ok(pm::PmOutcome {
            action: pm::PmAction::Install,
            plugin: Some(name.to_owned()),
            requirements: Vec::new(),
            executed_steps: Vec::new(),
            missing: Vec::new(),
            warnings: admission.warnings,
            no_op: true,
        });
    }
    if !yes_deps {
        if !interactive {
            bail!(
                "Installing plugin Python dependencies requires --yes-deps in a non-interactive session."
            );
        }
        println!("\n{name} declares Python dependencies:");
        if admission.requirements.is_empty() {
            println!("  - (declared in its pyproject.toml)");
        } else {
            for requirement in &admission.requirements {
                println!("  - {requirement}");
            }
        }
        if !ask_yes("  Prepare these with Hermes through PM now? [y/N]: ") {
            bail!("Python dependency install declined.");
        }
    }
    let options =
        PmOptions::gated(true, offline_requested(false) || config_offline(root)).with_env_timeout();
    let runner = default_runner();
    pm::install_plugin_dependencies(root, name, plugin_dir, &options, &runner)
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// Interactive TTY check shared with plugin CLI commands.
pub(crate) fn interactive() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Resolve `plugins.pm`-like offline preference from env/config only (flags override).
pub(crate) fn config_offline(root: &Path) -> bool {
    let Ok(text) = crate::profiles::read_config(root) else {
        return false;
    };
    if text.trim().is_empty() {
        return false;
    }
    let Ok(config) = hermes_config::document::parse_document(&text) else {
        return false;
    };
    hermes_config::document::get_path(&config, "plugins.pm.offline")
        .ok()
        .flatten()
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Resolve a plugin argument for `hermes pm`: explicit path, installed plugin id, or category dir.
pub(crate) fn resolve_plugin_dir(
    root: &Path,
    target: &str,
) -> Result<(String, std::path::PathBuf)> {
    let path = Path::new(target);
    if path.is_dir()
        && (path.join("plugin.yaml").is_file()
            || path.join("plugin.yml").is_file()
            || path.join("plugin.json").is_file())
    {
        let name = fs::read_to_string(path.join("plugin.yaml"))
            .ok()
            .or_else(|| fs::read_to_string(path.join("plugin.yml")).ok())
            .and_then(|text| {
                hermes_config::document::parse_document(&text)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
            })
            .or_else(|| {
                fs::read_to_string(path.join("plugin.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|value| {
                        value
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
            })
            .or_else(|| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| target.to_owned());
        return Ok((name, path.to_path_buf()));
    }
    if let Some((_dir_name, dir, _manifest)) =
        crate::plugins_cmd::installed_plugin_for_command(root, target)
    {
        return Ok((target.to_owned(), dir));
    }
    bail!(
        "Plugin {target:?} was not found as a plugin directory or installed plugin id (use `hermes plugins list`)."
    )
}

pub(crate) fn ensure_no_plugin_and_package(
    plugin: &Option<String>,
    packages: &[String],
) -> Result<()> {
    if plugin.is_none() && packages.is_empty() {
        bail!("Specify --plugin <name|path> and/or --package <requirement>.");
    }
    Ok(())
}

pub(crate) fn format_pm_error(error: pm::PmError) -> anyhow::Error {
    anyhow::anyhow!(error)
}
