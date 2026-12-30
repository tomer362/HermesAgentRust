//! cua-driver daemon + macOS CuaDriver.app launch seams (upstream
//! `tools/computer_use/cua_backend_daemon.py` and `cua_backend.py` daemon status).
//!
//! Bounded, deterministic contracts for the private embedded daemon: serve-argument
//! construction, LaunchServices attribution via `CuaDriver.app`, strict code-signature
//! identity validation, and `cua-driver status` socket liveness probes. Spawning the daemon is
//! left to hosts; every external probe goes through the injectable [`DriverRunner`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::computer_use::driver::{CUA_DRIVER_BUNDLE_ID, DriverRunner};

pub const CUA_DRIVER_TEAM_IDS: [&str; 2] = ["4YEC26S9KF", "YCK386LBJ7"];

/// Resolve the `CuaDriver.app` bundle carrying `driver_cmd` (derived from the resolved binary
/// path only — no `/Applications` fallback that could be a different install).
pub fn resolve_cua_driver_app_path(driver_cmd: &str) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(driver_cmd).unwrap_or_else(|_| PathBuf::from(driver_cmd));
    let text = resolved.to_string_lossy();
    // Normalize separators only for matching; slice the original string so the returned bundle
    // keeps the platform's native (and Windows verbatim) path spelling.
    let normalized = text.replace('\\', "/");
    let start = normalized.find(".app/Contents/MacOS/")?;
    let bundle = PathBuf::from(&text[..start + ".app".len()]);
    let executable = bundle.join("Contents/MacOS/cua-driver");
    is_executable(&executable).then_some(bundle)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SignatureFields {
    pub identifier: String,
    pub team_identifier: String,
}

/// Parse `codesign -dv` stderr lines (`Key=value`; the first occurrence of a key wins).
pub fn parse_codesign_output(output: &str) -> SignatureFields {
    let mut fields = SignatureFields::default();
    let mut saw_identifier = false;
    let mut saw_team = false;
    for line in output.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim().to_owned();
        if key == "Identifier" && !saw_identifier {
            fields.identifier = value;
            saw_identifier = true;
        } else if key == "TeamIdentifier" && !saw_team {
            fields.team_identifier = value;
            saw_team = true;
        }
    }
    fields
}

/// Validate parsed code-signature fields for the private daemon launch. Fails closed unless the
/// identifier is exactly `com.trycua.driver` and the team identifier is an official team, or an
/// unsigned/ad-hoc build is explicitly allowed via `computer_use.allow_unsigned_driver`.
pub fn validate_cua_driver_signature(
    fields: &SignatureFields,
    allow_unsigned_driver: bool,
) -> Result<(), String> {
    if fields.identifier != CUA_DRIVER_BUNDLE_ID {
        return Err(format!(
            "CuaDriver.app has identifier {:?}, expected {:?}; refusing to launch it.",
            fields.identifier, CUA_DRIVER_BUNDLE_ID
        ));
    }
    let team = fields.team_identifier.as_str();
    if CUA_DRIVER_TEAM_IDS.contains(&team) {
        return Ok(());
    }
    if matches!(team, "" | "not set") && allow_unsigned_driver {
        return Ok(());
    }
    Err(format!(
        "CuaDriver.app is signed by team {team:?}, expected one of {CUA_DRIVER_TEAM_IDS:?}; refusing to launch it. (Set computer_use.allow_unsigned_driver: true in config.yaml only for local unsigned driver builds.)"
    ))
}

/// Verify `app_path` with `codesign -dv` through the injectable runner and validate its identity.
pub fn validate_cua_driver_app(
    app_path: &Path,
    runner: &dyn DriverRunner,
    allow_unsigned_driver: bool,
) -> Result<(), String> {
    let app = app_path.to_string_lossy();
    let output = runner
        .run(
            "codesign",
            &["-dv", app.as_ref()],
            Duration::from_secs(15),
            &[],
        )
        .map_err(|error| format!("could not verify CuaDriver.app signature: {error}"))?;
    if output.status != 0 {
        return Err(format!(
            "CuaDriver.app at {} is not code-signed; refusing to launch it ({})",
            app_path.display(),
            output.stderr.trim()
        ));
    }
    let fields = parse_codesign_output(&format!("{}\n{}", output.stderr, output.stdout));
    validate_cua_driver_signature(&fields, allow_unsigned_driver)
}

/// Build the private-daemon `serve` arguments for a non-standard permission mode.
/// `bounded` requires an existing capability manifest; `unrestricted` adds the explicit
/// approval-bypass flag. `manifest_applies` mirrors upstream's v3/manifest-mode gate.
pub fn build_embedded_serve_args(
    permission_mode: &str,
    socket_path: &str,
    capability_manifest: Option<&Path>,
    manifest_applies: bool,
) -> Result<Vec<String>, String> {
    if !matches!(permission_mode, "unrestricted" | "bounded") {
        return Err(
            "embedded permission override supports unrestricted or bounded only".to_owned(),
        );
    }
    let manifest = capability_manifest
        .map(|path| path.to_path_buf())
        .filter(|path| !path.as_os_str().is_empty());
    if permission_mode == "bounded" && manifest.is_none() {
        return Err("bounded permission mode requires computer_use.capability_manifest".to_owned());
    }
    if let Some(path) = &manifest
        && !path.is_file()
    {
        return Err(format!("capability manifest not found: {}", path.display()));
    }
    let mut args = vec![
        "serve".to_owned(),
        "--embedded".to_owned(),
        "--socket".to_owned(),
        socket_path.to_owned(),
        "--no-permissions-gate".to_owned(),
        "--permission-mode".to_owned(),
        permission_mode.to_owned(),
    ];
    if permission_mode == "unrestricted" {
        args.push("--dangerously-bypass-approvals".to_owned());
    }
    if manifest_applies && let Some(path) = manifest {
        args.push("--capability-manifest".to_owned());
        args.push(path.display().to_string());
        args.push("--approve-capability-manifest".to_owned());
    }
    Ok(args)
}

/// Build the private-daemon spawn argv. Non-macOS runs the resolved driver directly; macOS
/// launches `CuaDriver.app` through LaunchServices so TCC grants stay attributed to
/// `com.trycua.driver`.
pub fn embedded_daemon_spawn_command(
    driver_cmd: &Path,
    serve_args: &[String],
    platform: &str,
    app_path: Option<&Path>,
) -> Result<Vec<String>, String> {
    if platform != "darwin" {
        let mut command = vec![driver_cmd.display().to_string()];
        command.extend(serve_args.iter().cloned());
        return Ok(command);
    }
    let resolved = match app_path {
        Some(path) => path.to_path_buf(),
        None => resolve_cua_driver_app_path(&driver_cmd.to_string_lossy()).ok_or_else(|| {
            "CuaDriver.app is required for private computer-use sessions on macOS. Run `hermes computer-use install` to restore it.".to_owned()
        })?,
    };
    let mut command = vec![
        "/usr/bin/open".to_owned(),
        "-n".to_owned(),
        "-g".to_owned(),
        "-a".to_owned(),
        resolved.display().to_string(),
        "--args".to_owned(),
    ];
    command.extend(serve_args.iter().cloned());
    Ok(command)
}

/// `cua-driver status [--socket PATH]` socket liveness: `Some(true)` when the daemon answers
/// (exit 0), `Some(false)` when the CLI says it is not running, `None` when the probe itself
/// failed (unknown).
pub fn cua_daemon_listening(
    runner: &dyn DriverRunner,
    binary: &str,
    socket_path: Option<&str>,
) -> Option<bool> {
    let mut args: Vec<&str> = vec!["status"];
    if let Some(socket) = socket_path {
        args.push("--socket");
        args.push(socket);
    }
    let output = runner
        .run(binary, &args, Duration::from_secs(3), &[])
        .ok()?;
    if output.status == 0 {
        return Some(true);
    }
    let combined = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    if combined.contains("not running") {
        Some(false)
    } else {
        None
    }
}

/// Daemon unit record parsed from a Linux systemd user unit or XDG autostart entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DaemonUnit {
    pub kind: String,
    pub unit: String,
    pub exec_target: String,
    pub runs_serve: bool,
    pub socket: Option<String>,
}

pub fn daemon_units_json(units: &[DaemonUnit]) -> Value {
    Value::Array(
        units
            .iter()
            .map(|unit| {
                json!({
                    "kind": unit.kind,
                    "unit": unit.unit,
                    "exec_target": unit.exec_target,
                    "runs_serve": unit.runs_serve,
                    "socket": unit.socket,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::driver::CommandOutput;

    type Reply = (Vec<&'static str>, Result<CommandOutput, String>);

    struct FakeRunner {
        replies: std::sync::Mutex<Vec<Reply>>,
        calls: std::sync::Mutex<Vec<(String, Vec<String>)>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<(Vec<&'static str>, Result<CommandOutput, String>)>) -> Self {
            Self {
                replies: std::sync::Mutex::new(replies),
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl DriverRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout: Duration,
            _env: &[(String, String)],
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push((
                program.to_owned(),
                args.iter().map(|arg| (*arg).to_owned()).collect(),
            ));
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() {
                return Err("no reply".to_owned());
            }
            let (_, reply) = replies.remove(0);
            reply
        }
    }

    fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    #[test]
    fn codesign_identity_rules_match_official_teams_and_unsigned_opt_in() {
        let official = parse_codesign_output(
            "Identifier=com.trycua.driver\nTeamIdentifier=4YEC26S9KF\nIdentifier=ignored",
        );
        assert_eq!(official.identifier, CUA_DRIVER_BUNDLE_ID);
        assert_eq!(official.team_identifier, "4YEC26S9KF");
        assert!(validate_cua_driver_signature(&official, false).is_ok());

        let wrong_id = SignatureFields {
            identifier: "com.trycua.driver.beta".to_owned(),
            team_identifier: "4YEC26S9KF".to_owned(),
        };
        assert!(
            validate_cua_driver_signature(&wrong_id, true)
                .unwrap_err()
                .contains("identifier")
        );
        let unsigned = SignatureFields {
            identifier: CUA_DRIVER_BUNDLE_ID.to_owned(),
            team_identifier: "not set".to_owned(),
        };
        assert!(validate_cua_driver_signature(&unsigned, false).is_err());
        assert!(validate_cua_driver_signature(&unsigned, true).is_ok());
        let wrong_team = SignatureFields {
            identifier: CUA_DRIVER_BUNDLE_ID.to_owned(),
            team_identifier: "EVILTEAM".to_owned(),
        };
        assert!(
            validate_cua_driver_signature(&wrong_team, true)
                .unwrap_err()
                .contains("EVILTEAM")
        );
    }

    #[test]
    fn app_validation_and_launchservices_argv_are_deterministic() {
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("CuaDriver.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let executable = app.join("Contents/MacOS/cua-driver");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let canonical_app = std::fs::canonicalize(&app).unwrap();
        assert_eq!(
            resolve_cua_driver_app_path(&executable.to_string_lossy()),
            Some(canonical_app.clone())
        );
        let runner = FakeRunner::new(vec![(
            vec!["-dv"],
            Ok(output(
                0,
                "",
                "Identifier=com.trycua.driver\nTeamIdentifier=YCK386LBJ7\n",
            )),
        )]);
        validate_cua_driver_app(&app, &runner, false).unwrap();
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].0, "codesign");
        assert_eq!(calls[0].1[0], "-dv");

        let args = build_embedded_serve_args("unrestricted", "/tmp/x.sock", None, false).unwrap();
        assert!(args.contains(&"serve".to_owned()));
        assert!(args.contains(&"--dangerously-bypass-approvals".to_owned()));
        assert!(build_embedded_serve_args("bounded", "/tmp/x.sock", None, false).is_err());
        let manifest = temp.path().join("manifest.json");
        std::fs::write(&manifest, "{}").unwrap();
        let bounded =
            build_embedded_serve_args("bounded", "/tmp/x.sock", Some(&manifest), true).unwrap();
        assert!(bounded.contains(&"--capability-manifest".to_owned()));
        assert!(bounded.contains(&"--approve-capability-manifest".to_owned()));
        assert!(build_embedded_serve_args("standard", "/tmp/x.sock", None, false).is_err());

        let direct = embedded_daemon_spawn_command(
            Path::new("/usr/local/bin/cua-driver"),
            &args,
            "linux",
            None,
        )
        .unwrap();
        assert_eq!(direct[0], "/usr/local/bin/cua-driver");
        let mac = embedded_daemon_spawn_command(&executable, &args, "darwin", Some(&app)).unwrap();
        let prefix: Vec<&str> = mac[..6].iter().map(String::as_str).collect();
        assert_eq!(
            prefix.as_slice(),
            &[
                "/usr/bin/open",
                "-n",
                "-g",
                "-a",
                app.to_string_lossy().as_ref(),
                "--args"
            ]
        );
        assert_eq!(mac[6], "serve");
    }

    #[test]
    fn daemon_liveness_reports_true_false_and_unknown() {
        let runner = FakeRunner::new(vec![
            (vec![], Ok(output(0, "ok", ""))),
            (vec![], Ok(output(1, "", "daemon not running"))),
            (vec![], Ok(output(1, "", "weird failure"))),
        ]);
        assert_eq!(
            cua_daemon_listening(&runner, "cua-driver", Some("/tmp/a.sock")),
            Some(true)
        );
        assert_eq!(
            cua_daemon_listening(&runner, "cua-driver", None),
            Some(false)
        );
        assert_eq!(cua_daemon_listening(&runner, "cua-driver", None), None);
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].1, vec!["status", "--socket", "/tmp/a.sock"]);
        assert_eq!(calls[1].1, vec!["status"]);
    }
}
