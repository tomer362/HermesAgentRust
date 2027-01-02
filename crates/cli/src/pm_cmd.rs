//! `hermes pm` — bounded Python package manager CLI: plan, install, remove, admit and verify.
//!
//! The heavy upstream PM (uv workspaces/generations/core checkout) is out of scope. These
//! commands operate on plugin Python declarations or explicit requirements through the
//! profile-local PM environment with explicit confirmation, offline/network gates, a scrubbed
//! environment, injectable fake interpreter seams and deterministic JSON output.

use std::path::Path;

use anyhow::{Result, bail};
use clap::Subcommand;
use hermes_tools::plugins::latest_pm_receipt;
use hermes_tools::plugins::pm::{self, PmAction as CorePmAction, PmOptions, PmPlan};

use crate::plugin_pm;

#[derive(Subcommand)]
pub(crate) enum PmAction {
    /// Show the deterministic package plan without changing anything.
    Plan {
        /// Plugin directory or installed plugin id.
        #[arg(long)]
        plugin: Option<String>,
        /// Admitted PEP 508 requirement (repeatable).
        #[arg(long = "package")]
        packages: Vec<String>,
        /// Disallow network resolution.
        #[arg(long)]
        offline: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List recorded PM owners and their locked requirements.
    List {
        /// Limit output to one plugin/owner id.
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Install admitted requirements into the profile-local PM environment.
    Install {
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        /// Confirm package changes non-interactively.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Disallow network resolution.
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Upgrade recorded requirements (pip --upgrade) and refresh the lock hash.
    Update {
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove recorded or explicit requirements.
    #[command(visible_alias = "uninstall")]
    Remove {
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Validate requirement declarations/network gates without executing commands.
    Admit {
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Verify declared requirements against the PM interpreter's installed metadata.
    Verify {
        #[arg(long)]
        plugin: Option<String>,
        #[arg(long = "package")]
        packages: Vec<String>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print the latest PM sync receipt.
    Status,
    /// Check PM state, lock, requirements and interpreter integrity.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Remove stale PM atomic-write temp files.
    Gc {
        #[arg(long, short = 'y')]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
}

fn options(root: &Path, offline: bool, confirmed: bool) -> PmOptions {
    let offline = plugin_pm::offline_requested(offline) || plugin_pm::config_offline(root);
    plugin_pm::apply_pm_policy(
        root,
        PmOptions::gated(confirmed, offline).with_env_timeout(),
    )
}

fn combine_requirements(
    root: &Path,
    plugin: &Option<String>,
    packages: &[String],
) -> Result<(Option<String>, Vec<String>)> {
    plugin_pm::ensure_no_plugin_and_package(plugin, packages)?;
    let mut requirements = packages.to_vec();
    let owner = if let Some(target) = plugin {
        let (name, dir) = plugin_pm::resolve_plugin_dir(root, target)?;
        let declaration = pm::read_python_declaration(&dir).map_err(|error| {
            anyhow::anyhow!("invalid Python dependency declaration for '{name}': {error}")
        })?;
        let admission = pm::admit_requirements(Some(&name), &declaration, None);
        if !admission.admitted {
            bail!(
                "Python dependency admission refused for '{name}': {}",
                admission.errors.join("; ")
            );
        }
        for requirement in declaration.install_requirements() {
            if !requirements.contains(&requirement) {
                requirements.push(requirement);
            }
        }
        Some(name)
    } else {
        None
    };
    Ok((owner, requirements))
}

fn confirm(prompt: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if plugin_pm::interactive() {
        return Ok(plugin_pm::ask_yes(prompt));
    }
    Ok(false)
}

fn print_plan(plan: &PmPlan, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(plan)?);
        return Ok(());
    }
    println!(
        "PM plan ({:?}) — profile {}",
        plan.action,
        plan.profile.display()
    );
    if let Some(plugin) = &plan.plugin {
        println!("  plugin: {plugin}");
    }
    if plan.requirements.is_empty() {
        println!("  requirements: (none)");
    } else {
        println!("  requirements: {}", plan.requirements.join(", "));
    }
    println!(
        "  gates: confirmation={} network={} offline={}",
        plan.needs_confirmation, plan.needs_network, plan.offline
    );
    for warning in &plan.warnings {
        println!("  warning: {warning}");
    }
    for (index, step) in plan.steps.iter().enumerate() {
        println!(
            "  {}. {} [{}]{}",
            index + 1,
            step.id,
            step.program,
            if step.requires_network {
                " (network)"
            } else {
                ""
            }
        );
        println!("     {}", step.args.join(" "));
    }
    if plan.no_op {
        println!("  no changes required");
    }
    Ok(())
}

pub(crate) fn run(root: &Path, action: PmAction) -> Result<()> {
    match action {
        PmAction::List { plugin, json } => {
            let owners = pm::list_pm_owners(root).map_err(plugin_pm::format_pm_error)?;
            let selected: std::collections::BTreeMap<_, _> = if let Some(plugin) = plugin {
                let wanted = plugin.trim();
                owners
                    .into_iter()
                    .filter(|(owner, _)| owner == wanted)
                    .collect()
            } else {
                owners
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&selected)?);
            } else if selected.is_empty() {
                println!("No PM-managed requirements recorded.");
            } else {
                for (owner, entry) in &selected {
                    println!(
                        "{}: {} (verified={}, hash={})",
                        owner,
                        if entry.requirements.is_empty() {
                            "(none)".to_owned()
                        } else {
                            entry.requirements.join(", ")
                        },
                        entry.verified,
                        if entry.requirements_hash.is_empty() {
                            "(none)"
                        } else {
                            entry.requirements_hash.as_str()
                        }
                    );
                }
            }
            Ok(())
        }
        PmAction::Plan {
            plugin,
            packages,
            offline,
            json,
        } => {
            let opts = options(root, offline, false);
            if let Some(plugin_arg) = &plugin
                && packages.is_empty()
            {
                let (name, dir) = plugin_pm::resolve_plugin_dir(root, plugin_arg)?;
                let (plan, _admission) = pm::plan_plugin_install(root, &name, &dir, &opts)
                    .map_err(plugin_pm::format_pm_error)?;
                return print_plan(&plan, json);
            }
            let (owner, requirements) = combine_requirements(root, &plugin, &packages)?;
            let plan = pm::plan_requirements(
                root,
                CorePmAction::Plan,
                owner.as_deref(),
                &requirements,
                &opts,
            )
            .map_err(plugin_pm::format_pm_error)?;
            print_plan(&plan, json)
        }
        PmAction::Install {
            plugin,
            packages,
            yes,
            offline,
            json,
        } => {
            let confirmed = confirm("Install these Python packages with PM? [y/N]: ", yes)?;
            if !confirmed {
                bail!(
                    "PM install requires explicit confirmation (pass --yes, or run interactively)."
                );
            }
            let opts = options(root, offline, true);
            let (owner, requirements) = combine_requirements(root, &plugin, &packages)?;
            let runner = plugin_pm::default_runner();
            let outcome = if let Some(plugin_arg) = &plugin
                && packages.is_empty()
            {
                let (name, dir) = plugin_pm::resolve_plugin_dir(root, plugin_arg)?;
                pm::install_plugin_dependencies(root, &name, &dir, &opts, &runner)
                    .map_err(plugin_pm::format_pm_error)?
            } else {
                pm::install_requirements(
                    root,
                    owner.as_deref().unwrap_or("cli"),
                    &requirements,
                    &opts,
                    &runner,
                )
                .map_err(plugin_pm::format_pm_error)?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "\u{2713} PM install complete: {} requirement(s), steps: {}",
                    outcome.requirements.len(),
                    if outcome.executed_steps.is_empty() {
                        "(none)".to_owned()
                    } else {
                        outcome.executed_steps.join(", ")
                    }
                );
                for warning in &outcome.warnings {
                    eprintln!("warning: {warning}");
                }
            }
            Ok(())
        }
        PmAction::Update {
            plugin,
            packages,
            yes,
            offline,
            json,
        } => {
            let confirmed = confirm("Update these Python packages with PM? [y/N]: ", yes)?;
            if !confirmed {
                bail!(
                    "PM update requires explicit confirmation (pass --yes, or run interactively)."
                );
            }
            let opts = options(root, offline, true);
            let (owner, requirements) = combine_requirements(root, &plugin, &packages)?;
            let runner = plugin_pm::default_runner();
            let outcome = if let Some(plugin_arg) = &plugin
                && packages.is_empty()
            {
                let (name, dir) = plugin_pm::resolve_plugin_dir(root, plugin_arg)?;
                pm::update_plugin_dependencies(root, &name, &dir, &opts, &runner)
                    .map_err(plugin_pm::format_pm_error)?
            } else {
                pm::update_requirements(
                    root,
                    owner.as_deref().unwrap_or("cli"),
                    &requirements,
                    &opts,
                    &runner,
                )
                .map_err(plugin_pm::format_pm_error)?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "\u{2713} PM update complete: {} requirement(s), steps: {}",
                    outcome.requirements.len(),
                    if outcome.executed_steps.is_empty() {
                        "(none)".to_owned()
                    } else {
                        outcome.executed_steps.join(", ")
                    }
                );
                for warning in &outcome.warnings {
                    eprintln!("warning: {warning}");
                }
            }
            Ok(())
        }
        PmAction::Remove {
            plugin,
            packages,
            yes,
            offline,
            json,
        } => {
            let confirmed = confirm("Remove these Python packages with PM? [y/N]: ", yes)?;
            if !confirmed {
                bail!(
                    "PM remove requires explicit confirmation (pass --yes, or run interactively)."
                );
            }
            let opts = options(root, offline, true);
            let owner = if let Some(target) = &plugin {
                let (name, _dir) = plugin_pm::resolve_plugin_dir(root, target)?;
                Some(name)
            } else if !packages.is_empty() {
                Some("cli".to_owned())
            } else {
                None
            };
            let runner = plugin_pm::default_runner();
            let outcome =
                pm::remove_requirements(root, owner.as_deref(), &packages, &opts, &runner)
                    .map_err(plugin_pm::format_pm_error)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else if outcome.no_op {
                println!("PM remove: nothing recorded to remove");
            } else {
                println!(
                    "\u{2713} PM remove complete: {} requirement(s)",
                    outcome.requirements.len()
                );
            }
            Ok(())
        }
        PmAction::Admit {
            plugin,
            packages,
            json,
        } => {
            plugin_pm::ensure_no_plugin_and_package(&plugin, &packages)?;
            let admission = if let Some(target) = &plugin {
                let (name, dir) = plugin_pm::resolve_plugin_dir(root, target)?;
                pm::admit_plugin(&name, &dir).map_err(plugin_pm::format_pm_error)?
            } else {
                let declaration = pm::PythonDeclaration {
                    requirements: packages.clone(),
                    requires_python: None,
                    pyproject: None,
                    pyproject_installs: false,
                    external: false,
                    package_name: None,
                };
                pm::admit_requirements(None, &declaration, None)
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&admission)?);
            } else {
                println!(
                    "{} Python dependency admission{}",
                    if admission.admitted {
                        "\u{2713}"
                    } else {
                        "\u{2717}"
                    },
                    admission
                        .plugin
                        .as_deref()
                        .map(|name| format!(" for {name}"))
                        .unwrap_or_default()
                );
                for requirement in &admission.requirements {
                    println!("  requirement: {requirement}");
                }
                for warning in &admission.warnings {
                    println!("  warning: {warning}");
                }
                for error in &admission.errors {
                    println!("  error: {error}");
                }
            }
            if !admission.admitted {
                bail!("Python dependency admission refused");
            }
            Ok(())
        }
        PmAction::Verify {
            plugin,
            packages,
            offline,
            json,
        } => {
            let opts = options(root, offline, false);
            let (owner, requirements) = combine_requirements(root, &plugin, &packages)?;
            let runner = plugin_pm::default_runner();
            let outcome = if let Some(plugin_arg) = &plugin
                && packages.is_empty()
            {
                let (name, dir) = plugin_pm::resolve_plugin_dir(root, plugin_arg)?;
                pm::verify_plugin_dependencies(root, &name, &dir, &opts, &runner)
                    .map_err(plugin_pm::format_pm_error)?
            } else {
                pm::verify_requirements_only(root, &requirements, &opts, &runner)
                    .map_err(plugin_pm::format_pm_error)?
            };
            let _ = owner;
            if json {
                println!("{}", serde_json::to_string_pretty(&outcome)?);
            } else {
                println!(
                    "\u{2713} PM verify: {} requirement(s) satisfied",
                    outcome.requirements.len()
                );
            }
            Ok(())
        }
        PmAction::Status => {
            match latest_pm_receipt(root) {
                Some(receipt) => println!("{}", serde_json::to_string_pretty(&receipt)?),
                None => println!("no pm sync receipt yet (no PM operation has run)"),
            }
            Ok(())
        }
        PmAction::Doctor { json } => {
            let opts = options(root, false, false);
            let report = pm::doctor_pm(root, &opts);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "PM doctor: {} owner(s), {} lock owner(s), interpreter {}",
                    report.owners,
                    report.lock_owners,
                    report.interpreter.as_deref().unwrap_or("(not created)")
                );
                for finding in &report.findings {
                    println!(
                        "  [{}] {}: {}",
                        finding.severity, finding.code, finding.message
                    );
                }
                println!(
                    "{} PM doctor found no errors",
                    if report.ok { "\u{2713}" } else { "\u{2717}" }
                );
            }
            if !report.ok {
                bail!("PM doctor found errors");
            }
            Ok(())
        }
        PmAction::Gc { yes, json } => {
            if !confirm("Remove stale PM temp files? [y/N]: ", yes)? {
                bail!("PM gc requires explicit confirmation (pass --yes, or run interactively).");
            }
            let opts = options(root, false, true);
            let report = pm::gc_pm(root, &opts).map_err(plugin_pm::format_pm_error)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "\u{2713} PM gc: removed {} temp file(s), kept {} owner(s)",
                    report.removed_temp_files.len(),
                    report.owners
                );
            }
            Ok(())
        }
    }
}
