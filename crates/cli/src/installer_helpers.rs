//! Installer and launch-script parity helpers.
//!
//! Bounded ports of the `scripts/install.sh` stage protocol/argument surface, the
//! `scripts/install.ps1` manifest stage table, `scripts/_activation.py` activation guard
//! messages, and the POSIX/Windows launcher entry-point contract from
//! `hermes_cli/_launchers.py`.

#![allow(dead_code)]

use serde_json::{Value, json};

pub const PROTOCOL_VERSION: u32 = 1;
pub const ACTIVATION_ENV_VAR: &str = "__HERMES_ACTIVATED";
pub const POSIX_ACTIVATION_COMMAND: &str = "source ./activate";
pub const WINDOWS_ACTIVATION_COMMAND: &str = ". .\\activate.ps1";
pub const WINDOWS_BIN_LAUNCHERS: [&str; 2] = ["hermes", "hermes-acp"];
pub const DEFAULT_INSTALL_DIR_SUFFIX: &str = "hermes-agent";

/// One stage row of the installer manifest (`install.sh::stage_record` / `install.ps1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallStage {
    pub name: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub needs_user_input: bool,
}

/// The single authoritative stage ladder (`install.sh::stage_names`).
pub fn install_stages(include_desktop: bool) -> Vec<InstallStage> {
    let product_title = if include_desktop {
        "Install command and app + desktop"
    } else {
        "Install command and app"
    };
    vec![
        InstallStage {
            name: "prerequisites",
            title: "System prerequisites",
            category: "runtime",
            needs_user_input: false,
        },
        InstallStage {
            name: "repository",
            title: "Download Hermes Agent",
            category: "runtime",
            needs_user_input: false,
        },
        InstallStage {
            name: "venv",
            title: "Create Python environment",
            category: "runtime",
            needs_user_input: false,
        },
        InstallStage {
            name: "python-deps",
            title: "Install Python dependencies",
            category: "runtime",
            needs_user_input: false,
        },
        InstallStage {
            name: "config",
            title: "Prepare config and skills",
            category: "configuration",
            needs_user_input: false,
        },
        InstallStage {
            name: "products",
            title: product_title,
            category: "runtime",
            needs_user_input: false,
        },
        InstallStage {
            name: "setup",
            title: "Configure API keys and settings",
            category: "configuration",
            needs_user_input: true,
        },
        InstallStage {
            name: "gateway",
            title: "Configure gateway service",
            category: "configuration",
            needs_user_input: true,
        },
        InstallStage {
            name: "complete",
            title: "Finish install",
            category: "runtime",
            needs_user_input: false,
        },
    ]
}

/// Stage row lookup, including `desktop` (dispatchable directly, never listed).
pub fn install_stage_record(name: &str, include_desktop: bool) -> Option<InstallStage> {
    if name == "desktop" {
        return Some(InstallStage {
            name: "desktop",
            title: "Build desktop app",
            category: "runtime",
            needs_user_input: false,
        });
    }
    install_stages(include_desktop)
        .into_iter()
        .find(|stage| stage.name == name)
}

/// Exact compact JSON manifest (`install.sh::emit_manifest`) preserving upstream key order.
pub fn install_manifest_json(include_desktop: bool) -> String {
    let mut stages = String::new();
    for (index, stage) in install_stages(include_desktop).into_iter().enumerate() {
        if index > 0 {
            stages.push(',');
        }
        stages.push_str(&format!(
            "{{\"name\":\"{}\",\"title\":\"{}\",\"category\":\"{}\",\"needs_user_input\":{}}}",
            stage.name, stage.title, stage.category, stage.needs_user_input
        ));
    }
    format!("{{\"protocol_version\":{PROTOCOL_VERSION},\"stages\":[{stages}]}}")
}

/// Manifest as a JSON value for in-process consumers/tests.
pub fn install_manifest_value(include_desktop: bool) -> Value {
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "stages": install_stages(include_desktop).into_iter().map(|stage| json!({
            "name": stage.name,
            "title": stage.title,
            "category": stage.category,
            "needs_user_input": stage.needs_user_input,
        })).collect::<Vec<_>>(),
    })
}

/// Default install directory layout (`$HERMES_HOME/hermes-agent`).
pub fn default_install_dir(hermes_home: &str) -> String {
    format!(
        "{}/{}",
        hermes_home.trim_end_matches('/'),
        DEFAULT_INSTALL_DIR_SUFFIX
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallerArgs {
    pub branch: String,
    pub install_commit: Option<String>,
    pub channel: Option<String>,
    pub install_dir: Option<String>,
    pub hermes_home: Option<String>,
    pub stage: Option<String>,
    pub manifest: bool,
    pub json: bool,
    pub non_interactive: bool,
    pub include_desktop: bool,
    pub verbose: bool,
    pub skip_browser: bool,
    pub skip_computer_use: bool,
    pub help: bool,
}

impl Default for InstallerArgs {
    fn default() -> Self {
        Self {
            branch: "main".to_owned(),
            install_commit: None,
            channel: None,
            install_dir: None,
            hermes_home: None,
            stage: None,
            manifest: false,
            json: false,
            non_interactive: false,
            include_desktop: false,
            verbose: false,
            skip_browser: false,
            skip_computer_use: false,
            help: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallerArgError {
    pub exit_code: i32,
    pub message: String,
}

/// Parse `install.sh` arguments (both POSIX and PowerShell spellings).
pub fn parse_installer_args(args: &[String]) -> Result<InstallerArgs, InstallerArgError> {
    let mut parsed = InstallerArgs::default();
    let mut index = 0;
    while index < args.len() {
        let option = args[index].as_str();
        let value_option = |parsed: &mut InstallerArgs, option: &str, value: String| match option {
            "--branch" | "-Branch" => parsed.branch = value,
            "--commit" | "-Commit" => parsed.install_commit = Some(value),
            "--channel" | "-Channel" => parsed.channel = Some(value),
            "--dir" => parsed.install_dir = Some(value),
            "--hermes-home" | "-HermesHome" => parsed.hermes_home = Some(value),
            "--stage" | "-Stage" => parsed.stage = Some(value),
            _ => {}
        };
        match option {
            "--branch" | "-Branch" | "--commit" | "-Commit" | "--channel" | "-Channel"
            | "--dir" | "--hermes-home" | "-HermesHome" | "--stage" | "-Stage" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(InstallerArgError {
                        exit_code: 2,
                        message: format!("{option} needs a value"),
                    });
                };
                if value.is_empty() || value.starts_with('-') {
                    return Err(InstallerArgError {
                        exit_code: 2,
                        message: format!("{option} needs a value"),
                    });
                }
                value_option(&mut parsed, option, value.clone());
                index += 2;
            }
            "--manifest" | "-Manifest" => {
                parsed.manifest = true;
                index += 1;
            }
            "--json" | "-Json" => {
                parsed.json = true;
                index += 1;
            }
            "--non-interactive" | "-NonInteractive" | "--skip-setup" => {
                parsed.non_interactive = true;
                index += 1;
            }
            "--skip-browser" | "--no-playwright" | "-SkipBrowser" => {
                parsed.skip_browser = true;
                index += 1;
            }
            "--skip-computer-use" | "-SkipComputerUse" => {
                parsed.skip_computer_use = true;
                index += 1;
            }
            "--include-desktop" | "-IncludeDesktop" => {
                parsed.include_desktop = true;
                index += 1;
            }
            "--verbose" | "-Verbose" => {
                parsed.verbose = true;
                index += 1;
            }
            "-h" | "--help" => {
                parsed.help = true;
                index += 1;
            }
            other => {
                return Err(InstallerArgError {
                    exit_code: 1,
                    message: format!("unknown option: {other}"),
                });
            }
        }
    }
    match parsed.channel.as_deref() {
        None | Some("") | Some("stable") | Some("main") => {}
        Some(other) => {
            return Err(InstallerArgError {
                exit_code: 2,
                message: format!("--channel must be stable or main, not {other}"),
            });
        }
    }
    Ok(parsed)
}

/// Effective channel after the installer default (`stable`).
pub fn effective_install_channel(args: &InstallerArgs) -> &str {
    match args.channel.as_deref() {
        Some("main") => "main",
        _ => "stable",
    }
}

/// Help text from `install.sh -h`.
pub fn installer_help_text() -> String {
    [
        "Usage: install.sh [--channel stable|main] [--branch NAME] [--commit SHA]",
        "                  [--dir PATH] [--hermes-home PATH]",
        "                  [--manifest] [--stage NAME] [--json]",
        "                  [--non-interactive] [--include-desktop] [--verbose]",
        "                  [--skip-browser] [--skip-computer-use]",
    ]
    .join("\n")
}

/// Activation command for the caller's shell (`scripts/_activation.py::activation_command`).
pub fn activation_command(
    is_windows: bool,
    msystem: Option<&str>,
    shell: Option<&str>,
) -> &'static str {
    if !is_windows {
        return POSIX_ACTIVATION_COMMAND;
    }
    let shell_name = shell
        .map(|shell| shell.rsplit(['/', '\\']).next().unwrap_or(shell))
        .unwrap_or("");
    if msystem.is_some_and(|value| !value.is_empty()) || matches!(shell_name, "bash" | "sh" | "zsh")
    {
        POSIX_ACTIVATION_COMMAND
    } else {
        WINDOWS_ACTIVATION_COMMAND
    }
}

/// `scripts/_activation.py::require_activation` error text (None when activated).
pub fn activation_required_message(
    activated: bool,
    script_name: &str,
    is_windows: bool,
    msystem: Option<&str>,
    shell: Option<&str>,
) -> Option<String> {
    if activated {
        return None;
    }
    let script = if script_name.is_empty() {
        "this script"
    } else {
        script_name
    };
    let command = activation_command(is_windows, msystem, shell);
    Some(format!(
        "{script}: the Hermes environment is not activated.\nFrom the repository root, run:\n\n    {command}\n\nthen re-run this script."
    ))
}

/// Entry-point contract mirroring `[project.scripts]` (`hermes_cli/_launchers.py::ENTRY_POINTS`).
pub fn entry_point(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "hermes" => Some(("hermes_cli.main", "main")),
        "hermes-acp" => Some(("acp_adapter.entry", "main")),
        _ => None,
    }
}

/// POSIX single-quote a shell word (`shlex.quote`).
pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
                )
        })
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `shlex.join` for launcher command arrays.
pub fn shell_join(command: &[String]) -> String {
    command
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ")
}

/// POSIX launcher script body (`_launchers.py::_write_shell`).
pub fn shell_launcher_body(command: &[String]) -> String {
    format!("#!/bin/sh\nexec {} \"$@\"\n", shell_join(command))
}

/// Environment pin helper used by shell launchers (`export KEY='value'`).
pub fn shell_export(key: &str, value: &str) -> String {
    format!("export {key}={}", shell_quote(value))
}

/// `runtime_command` argument shape (the Python bootstrap payload is Python-specific; this
/// helper exposes the stable machine boundary args contract).
pub fn runtime_command_argv(python: &str, bootstrap: &str, args: &[String]) -> Vec<String> {
    let mut argv = vec![
        python.to_owned(),
        "-I".to_owned(),
        "-c".to_owned(),
        bootstrap.to_owned(),
    ];
    argv.extend(args.iter().cloned());
    argv
}

/// Parse `--print-runtime-command [--module M] [--] args` argv tail into `(module, args)`.
pub fn parse_print_runtime_command(argv: &[String]) -> Result<(String, Vec<String>), String> {
    let mut module = "hermes_cli.main".to_owned();
    let mut index = 0;
    let mut rest = Vec::new();
    while index < argv.len() {
        match argv[index].as_str() {
            "--module" => {
                let Some(value) = argv.get(index + 1) else {
                    return Err("--module needs a value".to_owned());
                };
                module = value.clone();
                index += 2;
            }
            "--" => {
                rest.extend(argv[index + 1..].iter().cloned());
                break;
            }
            other => {
                rest.push(other.to_owned());
                index += 1;
            }
        }
    }
    Ok((module, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_matches_upstream_order_titles_and_desktop_variant() {
        let manifest = install_manifest_json(false);
        assert!(manifest.starts_with("{\"protocol_version\":1,\"stages\":["));
        assert!(manifest.contains(
            "{\"name\":\"products\",\"title\":\"Install command and app\",\"category\":\"runtime\",\"needs_user_input\":false}"
        ));
        assert!(manifest.contains(
            "{\"name\":\"setup\",\"title\":\"Configure API keys and settings\",\"category\":\"configuration\",\"needs_user_input\":true}"
        ));
        assert!(!manifest.contains("desktop"));
        let parsed: Value = serde_json::from_str(&manifest).unwrap();
        assert_eq!(parsed["stages"].as_array().unwrap().len(), 9);
        assert_eq!(parsed["stages"][0]["name"], "prerequisites");
        assert_eq!(parsed["stages"][8]["name"], "complete");
        let desktop = install_manifest_json(true);
        assert!(desktop.contains("\"title\":\"Install command and app + desktop\""));
        assert_eq!(
            install_stage_record("desktop", false).unwrap().title,
            "Build desktop app"
        );
        assert!(install_stage_record("missing", false).is_none());
        assert_eq!(install_manifest_value(true)["protocol_version"], 1);
    }

    #[test]
    fn argument_parser_matches_install_sh_errors_and_aliases() {
        let parse = |args: &[&str]| -> Result<InstallerArgs, InstallerArgError> {
            parse_installer_args(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>())
        };
        let parsed = parse(&[
            "--channel",
            "main",
            "--branch",
            "dev",
            "--commit",
            "abc",
            "--dir",
            "/opt/hermes",
            "--hermes-home",
            "/tmp/home",
            "--stage",
            "products",
            "--json",
            "--non-interactive",
            "--include-desktop",
            "--verbose",
            "--skip-browser",
            "--skip-computer-use",
        ])
        .unwrap();
        assert_eq!(parsed.channel.as_deref(), Some("main"));
        assert_eq!(parsed.branch, "dev");
        assert_eq!(parsed.install_commit.as_deref(), Some("abc"));
        assert_eq!(parsed.install_dir.as_deref(), Some("/opt/hermes"));
        assert_eq!(parsed.hermes_home.as_deref(), Some("/tmp/home"));
        assert_eq!(parsed.stage.as_deref(), Some("products"));
        assert!(parsed.json && parsed.non_interactive && parsed.include_desktop && parsed.verbose);
        assert!(parsed.skip_browser && parsed.skip_computer_use);
        assert_eq!(effective_install_channel(&parsed), "main");
        let parsed = parse(&["-Branch", "x", "-Manifest", "-NonInteractive"]).unwrap();
        assert_eq!(parsed.branch, "x");
        assert!(parsed.manifest && parsed.non_interactive);
        assert_eq!(effective_install_channel(&parsed), "stable");
        assert!(parse(&["--help"]).unwrap().help);
        let error = parse(&["--channel", "canary"]).unwrap_err();
        assert_eq!(error.exit_code, 2);
        assert_eq!(
            error.message,
            "--channel must be stable or main, not canary"
        );
        let error = parse(&["--branch"]).unwrap_err();
        assert_eq!(error.exit_code, 2);
        assert!(error.message.contains("needs a value"));
        let error = parse(&["--branch", "--json"]).unwrap_err();
        assert_eq!(error.exit_code, 2);
        let error = parse(&["--bogus"]).unwrap_err();
        assert_eq!(error.exit_code, 1);
        assert_eq!(error.message, "unknown option: --bogus");
        assert!(installer_help_text().contains("Usage: install.sh"));
        assert_eq!(default_install_dir("/tmp/home/"), "/tmp/home/hermes-agent");
    }

    #[test]
    fn activation_messages_and_launcher_entry_contracts() {
        assert_eq!(activation_command(false, None, None), "source ./activate");
        assert_eq!(
            activation_command(true, None, Some("/bin/bash")),
            "source ./activate"
        );
        assert_eq!(
            activation_command(true, Some("MINGW64"), None),
            "source ./activate"
        );
        assert_eq!(
            activation_command(true, None, Some("pwsh")),
            ". .\\activate.ps1"
        );
        assert_eq!(
            activation_required_message(true, "script.py", false, None, None),
            None
        );
        let message = activation_required_message(false, "script.py", false, None, None).unwrap();
        assert!(message.starts_with("script.py: the Hermes environment is not activated."));
        assert!(message.contains("    source ./activate\n"));
        let message = activation_required_message(false, "", true, None, None).unwrap();
        assert!(message.starts_with("this script:"));
        assert!(message.contains(". .\\activate.ps1"));
        assert_eq!(entry_point("hermes"), Some(("hermes_cli.main", "main")));
        assert_eq!(
            entry_point("hermes-acp"),
            Some(("acp_adapter.entry", "main"))
        );
        assert_eq!(entry_point("missing"), None);
        assert_eq!(WINDOWS_BIN_LAUNCHERS, ["hermes", "hermes-acp"]);
        assert_eq!(shell_quote("plain"), "plain");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        let body = shell_launcher_body(&[
            "/usr/bin/python3".to_owned(),
            "-I".to_owned(),
            "-c".to_owned(),
            "print('x')".to_owned(),
        ]);
        assert_eq!(
            body,
            "#!/bin/sh\nexec /usr/bin/python3 -I -c 'print('\\''x'\\'')' \"$@\"\n"
        );
        assert_eq!(
            shell_export("HERMES_HOME", "/tmp/a b"),
            "export HERMES_HOME='/tmp/a b'"
        );
        let (module, args) = parse_print_runtime_command(&[
            "--module".to_owned(),
            "run_agent".to_owned(),
            "--".to_owned(),
            "chat".to_owned(),
        ])
        .unwrap();
        assert_eq!(module, "run_agent");
        assert_eq!(args, vec!["chat"]);
        assert!(parse_print_runtime_command(&["--module".to_owned()]).is_err());
        let argv = runtime_command_argv("python3", "bootstrap", &["a".to_owned()]);
        assert_eq!(argv[0], "python3");
        assert_eq!(argv[3], "bootstrap");
    }
}
