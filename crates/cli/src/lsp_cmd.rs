//! `hermes lsp` CLI subcommand (`agent/lsp/cli.py`): status / list / install /
//! install-all / which. Managed installs select the configured strategy and package manager
//! and stage binaries under `<profile>/lsp/bin/`.

use std::path::Path;

use anyhow::Result;
use clap::Subcommand;
use hermes_tools::lsp::install::{InstallEnv, LspInstaller, recipe_for, recipe_key_for_server};
use hermes_tools::lsp::servers::{
    LspConfig, ServerDef, builtin_servers, custom_servers, find_executable_in, load_lsp_config,
    spawn_command,
};
use serde_json::{Value, json};

#[derive(Subcommand)]
pub enum LspAction {
    /// Show LSP service status.
    Status {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List supported language servers.
    List {
        /// Only show servers whose binary is currently available.
        #[arg(long)]
        installed_only: bool,
    },
    /// Install a server binary.
    Install {
        /// Server id (e.g. pyright, gopls).
        server: String,
    },
    /// Install every server with a known auto-install recipe.
    InstallAll {
        /// Even attempt servers marked manual-install (best effort).
        #[arg(long)]
        include_manual: bool,
    },
    /// Print the resolved binary path for a server.
    Which {
        /// Server id.
        server: String,
    },
}

fn all_servers(config: &LspConfig) -> Vec<ServerDef> {
    let builtins = builtin_servers();
    let mut servers = custom_servers(&config.servers, &builtins);
    servers.extend(builtins);
    servers
}

fn is_custom(server: &ServerDef, config: &LspConfig) -> bool {
    server.custom_command.is_some()
        || (config
            .servers
            .get(&server.server_id)
            .and_then(|entry| entry.command.as_ref())
            .is_some()
            && !builtin_servers()
                .iter()
                .any(|builtin| builtin.server_id == server.server_id))
}

fn binary_status(installer: &LspInstaller, server: &ServerDef, config: &LspConfig) -> &'static str {
    if is_custom(server, config) {
        let entry = config.servers.get(&server.server_id);
        let command = entry.and_then(|entry| entry.command.as_ref());
        let resolved = command.and_then(|command| {
            let first = command.first()?;
            let path = Path::new(first);
            if path.components().count() > 1 || path.is_absolute() {
                path.exists().then_some(path.to_path_buf())
            } else {
                installer.env().path_dirs.iter().find_map(|dir| {
                    hermes_tools::lsp::servers::find_executable_in(first, std::slice::from_ref(dir))
                })
            }
        });
        return if resolved.is_some() {
            "installed"
        } else {
            "manual-only"
        };
    }
    let key = recipe_key_for_server(&server.server_id);
    let recipe = recipe_for(&key);
    if let Some(entry) = config.servers.get(&server.server_id)
        && spawn_command(server, entry).is_some()
    {
        return "installed";
    }
    if recipe.is_some() {
        return installer.detect_status(&key);
    }
    // No install recipe: available iff a configured/default binary resolves on PATH.
    if server
        .binaries
        .iter()
        .any(|binary| find_executable_in(binary, &installer.env().path_dirs).is_some())
    {
        "installed"
    } else {
        "manual-only"
    }
}

fn install_root(profile_root: &Path) -> InstallEnv {
    let config = load_lsp_config(Some(profile_root));
    InstallEnv::from_lsp_config(
        profile_root,
        &config.install_strategy,
        &config.package_manager,
    )
}

fn status_payload(profile_root: &Path) -> (LspConfig, Value) {
    let config = load_lsp_config(Some(profile_root));
    let installer = LspInstaller::new(install_root(profile_root));
    let registry: Vec<Value> = all_servers(&config)
        .iter()
        .map(|server| {
            json!({
                "server_id": server.server_id,
                "extensions": server.extensions,
                "description": server.description,
                "binary_status": binary_status(&installer, server, &config),
            })
        })
        .collect();
    let payload = json!({
        "service": {
            "enabled": config.enabled,
            "wait_mode": config.wait_mode,
            "wait_timeout": config.wait_timeout,
            "install_strategy": config.install_strategy,
            "package_manager": config.package_manager,
        },
        "registry": registry,
    });
    (config, payload)
}

pub fn run(profile_root: &Path, action: Option<LspAction>) -> Result<i32> {
    let action = action.unwrap_or(LspAction::Status { json: false });
    match action {
        LspAction::Status { json } => {
            let (config, payload) = status_payload(profile_root);
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
                return Ok(0);
            }
            println!("LSP Service");
            println!("===========");
            println!("  enabled:         {}", config.enabled);
            println!("  wait_mode:       {}", config.wait_mode);
            println!("  wait_timeout:    {}s", config.wait_timeout);
            println!("  install_strategy:{}", config.install_strategy);
            println!("  package_manager: {}", config.package_manager);
            let mut disabled = config
                .servers
                .iter()
                .filter(|(_, entry)| entry.disabled)
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            if !disabled.is_empty() {
                disabled.sort();
                println!("  disabled in cfg: {}", disabled.join(", "));
            }
            println!();
            println!("Registered Servers");
            println!("==================");
            let markers = |status: &str| match status {
                "installed" => "✓",
                "missing" => "·",
                _ => "?",
            };
            if let Some(rows) = payload["registry"].as_array() {
                for row in rows {
                    let server_id = row["server_id"].as_str().unwrap_or("");
                    let status = row["binary_status"].as_str().unwrap_or("");
                    let extensions: Vec<&str> = row["extensions"]
                        .as_array()
                        .map(|items| items.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let mut summary = extensions
                        .iter()
                        .take(5)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ");
                    if extensions.len() > 5 {
                        summary.push_str(&format!(", … (+{})", extensions.len() - 5));
                    }
                    println!(
                        "  {} {:<24} [{:<11}] {}",
                        markers(status),
                        server_id,
                        status,
                        summary
                    );
                }
            }
            Ok(0)
        }
        LspAction::List { installed_only } => {
            let config = load_lsp_config(Some(profile_root));
            let installer = LspInstaller::new(install_root(profile_root));
            for server in all_servers(&config) {
                let status = binary_status(&installer, &server, &config);
                if installed_only && status != "installed" {
                    continue;
                }
                println!(
                    "{:<24} [{:<11}] {}",
                    server.server_id,
                    status,
                    server.extensions.join(",")
                );
            }
            Ok(0)
        }
        LspAction::Install { server } => {
            let config = load_lsp_config(Some(profile_root));
            let installer = LspInstaller::new(install_root(profile_root));
            let Some(entry) = all_servers(&config)
                .into_iter()
                .find(|entry| entry.server_id == server)
            else {
                eprintln!("{server}: unknown language server (see `hermes lsp list`)");
                return Ok(2);
            };
            if binary_status(&installer, &entry, &config) == "installed" {
                println!("{server} already installed");
                return Ok(0);
            }
            let key = recipe_key_for_server(&server);
            let recipe = recipe_for(&key);
            println!("installing {server} (pkg={key}) ...");
            if installer.try_install(&key).is_some() {
                println!(
                    "installed: {}",
                    installer
                        .existing_binary_for_server(&server)
                        .unwrap_or_else(|| server.clone())
                );
                Ok(0)
            } else if recipe.is_some_and(|recipe| recipe.strategy == "manual") {
                eprintln!("{server}: this server requires a manual install. See documentation.");
                Ok(1)
            } else {
                eprintln!("{server}: install failed (see logs).");
                Ok(1)
            }
        }
        LspAction::InstallAll { include_manual } => {
            let config = load_lsp_config(Some(profile_root));
            let installer = LspInstaller::new(install_root(profile_root));
            let mut rc = 0;
            for server in builtin_servers() {
                let key = recipe_key_for_server(&server.server_id);
                let Some(recipe) = recipe_for(&key) else {
                    continue;
                };
                if recipe.strategy == "manual" && !include_manual {
                    continue;
                }
                if binary_status(&installer, &server, &config) == "installed" {
                    println!("  {:<24} already installed", server.server_id);
                    continue;
                }
                print!("  {:<24} installing ({key}) ... ", server.server_id);
                let installed = installer.try_install(&key);
                match installed {
                    Some(path) => println!("ok ({path})"),
                    None => {
                        println!("FAILED");
                        rc = 1;
                    }
                }
            }
            Ok(rc)
        }
        LspAction::Which { server } => {
            let installer = LspInstaller::new(install_root(profile_root));
            let key = recipe_key_for_server(&server);
            let bin = recipe_for(&key).map_or(server.as_str(), |recipe| recipe.bin);
            match installer.existing_binary(bin) {
                Some(path) => {
                    println!("{path}");
                    Ok(0)
                }
                None => {
                    eprintln!("{server}: not installed");
                    Ok(1)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_tools::lsp::install::InstallStrategy;

    #[test]
    fn status_payload_lists_registry_and_strategy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "lsp:\n  install_strategy: manual\n  package_manager: pnpm\n",
        )
        .unwrap();
        let (config, payload) = status_payload(dir.path());
        assert_eq!(config.install_strategy, "manual");
        assert_eq!(payload["service"]["install_strategy"], "manual");
        assert_eq!(payload["service"]["package_manager"], "pnpm");
        let registry = payload["registry"].as_array().unwrap();
        assert!(registry.iter().any(|row| row["server_id"] == "pyright"));
        assert!(registry.iter().all(|row| row["binary_status"].is_string()));
    }

    #[test]
    fn install_env_uses_configured_strategy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.yaml"),
            "lsp:\n  install_strategy: 'off'\n  package_manager: yarn\n",
        )
        .unwrap();
        let env = install_root(dir.path());
        assert_eq!(env.install_strategy, InstallStrategy::Off);
        assert_eq!(env.package_manager, "yarn");
    }
}
