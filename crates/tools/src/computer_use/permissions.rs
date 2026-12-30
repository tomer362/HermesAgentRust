//! Cross-platform Computer Use readiness and permission capability checks.
//!
//! Mirrors upstream `tools/computer_use/permissions.py` and the bounded parts of
//! `cua_backend_daemon.py`: macOS readiness requires both Accessibility and Screen Recording
//! TCC grants (reported by `cua-driver permissions status --json`); Windows/Linux readiness is
//! driver health (`cua-driver doctor --json`). `bounded` permission mode requires an existing
//! `computer_use.capability_manifest`; `unrestricted` is explicit approval-bypass mode.
//! Any driver probe is injectable through [`DriverRunner`] for deterministic tests.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_config::browser::ComputerUseSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::computer_use::driver::{
    CUA_DRIVER_BUNDLE_ID, DriverRunner, permission_mode, resolve_cua_driver_cmd,
};
use crate::media::profile_env;

pub const TCC_FIELDS: [&str; 2] = ["accessibility", "screen_recording"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub label: String,
    pub status: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerUseStatus {
    pub platform: String,
    pub platform_supported: bool,
    pub installed: bool,
    pub version: Option<String>,
    pub ready: Option<bool>,
    pub can_grant: bool,
    pub checks: Vec<Check>,
    pub source: Option<Value>,
    pub error: Option<String>,
    pub accessibility: Option<bool>,
    pub screen_recording: Option<bool>,
    pub screen_recording_capturable: Option<bool>,
}

impl ComputerUseStatus {
    fn base() -> Self {
        let platform = platform_name();
        Self {
            platform_supported: matches!(platform.as_str(), "darwin" | "win32" | "linux"),
            platform,
            installed: false,
            version: None,
            ready: None,
            can_grant: cfg!(target_os = "macos"),
            checks: Vec::new(),
            source: None,
            error: None,
            accessibility: None,
            screen_recording: None,
            screen_recording_capturable: None,
        }
    }
}

pub fn platform_name() -> String {
    if cfg!(target_os = "macos") {
        "darwin".to_owned()
    } else if cfg!(windows) {
        "win32".to_owned()
    } else {
        std::env::consts::OS.to_owned()
    }
}

/// Recovery text for stale TCC grants that no longer match the installed driver signature.
pub fn stale_tcc_grant_hint(missing: &[&str]) -> String {
    let services = |field: &str| match field {
        "accessibility" => Some("Accessibility"),
        "screen_recording" => Some("ScreenCapture"),
        _ => None,
    };
    let resets: Vec<String> = missing
        .iter()
        .filter_map(|field| services(field))
        .map(|service| format!("tccutil reset {service} {CUA_DRIVER_BUNDLE_ID}"))
        .collect();
    if resets.is_empty() {
        return String::new();
    }
    format!(
        "If System Settings already shows CuaDriver ON, the stored grant is stale (it no longer matches the installed driver's signature): run `{}`, then `hermes computer-use permissions grant`.",
        resets.join(" && ")
    )
}

fn doctor(runner: &dyn DriverRunner, binary: &str) -> Option<(bool, Vec<Check>)> {
    let output = runner
        .run(binary, &["doctor", "--json"], Duration::from_secs(12), &[])
        .ok()?;
    if output.status != 0 {
        return None;
    }
    let data: Value = serde_json::from_str(output.stdout.trim()).ok()?;
    let object = data.as_object()?;
    let checks = object
        .get("probes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|probe| {
            let map = probe.as_object()?;
            Some(Check {
                label: map
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                status: map
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                message: map
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            })
        })
        .collect();
    Some((
        object.get("ok").and_then(Value::as_bool).unwrap_or(false),
        checks,
    ))
}

fn mac_permissions(runner: &dyn DriverRunner, binary: &str, out: &mut ComputerUseStatus) {
    let result = runner.run(
        binary,
        &["permissions", "status", "--json"],
        Duration::from_secs(10),
        &[],
    );
    let output = match result {
        Ok(output) => output,
        Err(error) => {
            out.error = Some(if error.contains("timed out") {
                "cua-driver permissions status timed out".to_owned()
            } else {
                format!("cua-driver permissions status failed: {error}")
            });
            return;
        }
    };
    let Ok(data) = serde_json::from_str::<Value>(output.stdout.trim()) else {
        out.error = Some("cua-driver permissions status failed: invalid JSON".to_owned());
        return;
    };
    let Some(map) = data.as_object() else {
        out.error = Some("cua-driver permissions status failed: non-object JSON".to_owned());
        return;
    };
    out.accessibility = map.get("accessibility").and_then(Value::as_bool);
    out.screen_recording = map.get("screen_recording").and_then(Value::as_bool);
    out.screen_recording_capturable = map
        .get("screen_recording_capturable")
        .and_then(Value::as_bool);
    if let Some(source) = map.get("source").filter(|value| value.is_object()) {
        out.source = Some(source.clone());
    }
}

/// OS-aware readiness payload for `hermes computer-use status`, the dashboard route and tests.
pub fn computer_use_status(
    profile: &Path,
    runner: &dyn DriverRunner,
    driver_override: Option<&str>,
) -> ComputerUseStatus {
    let mut out = ComputerUseStatus::base();
    let Some(binary) = resolve_cua_driver_cmd(profile, driver_override) else {
        return out;
    };
    let binary = binary.to_string_lossy().into_owned();
    out.installed = true;
    if let Ok(output) = runner.run(&binary, &["--version"], Duration::from_secs(5), &[]) {
        let version = output.stdout.trim().to_owned();
        if !version.is_empty() {
            out.version = Some(version);
        }
    }
    let doctor_result = doctor(runner, &binary);
    if let Some((ok, checks)) = doctor_result {
        out.checks = checks;
        if out.platform != "darwin" {
            out.ready = Some(ok);
        }
    }
    if out.platform == "darwin" {
        mac_permissions(runner, &binary, &mut out);
        if out.error.is_none() {
            out.ready = Some(out.accessibility == Some(true) && out.screen_recording == Some(true));
        }
    }
    out
}

fn expand_profile_path(profile: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) =
            profile_env(profile, "HOME").or_else(|| profile_env(profile, "USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() {
        path
    } else {
        profile.join(path)
    }
}

/// Outcome of invoking `cua-driver permissions grant` through a driver runner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantOutcome {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub binary_missing: bool,
}

/// Run the cua-driver `permissions grant` request (macOS) through the injectable runner.
/// Non-macOS callers handle the platform refusal (exit 64) before calling; a missing driver
/// reports `binary_missing` with status 2.
pub fn request_permissions_grant(
    profile: &Path,
    runner: &dyn DriverRunner,
    override_cmd: Option<&str>,
) -> GrantOutcome {
    let Some(binary) = resolve_cua_driver_cmd(profile, override_cmd) else {
        return GrantOutcome {
            status: 2,
            stdout: String::new(),
            stderr: String::new(),
            binary_missing: true,
        };
    };
    let binary = binary.to_string_lossy().into_owned();
    match runner.run(
        &binary,
        &["permissions", "grant"],
        Duration::from_secs(300),
        &[],
    ) {
        Ok(output) => GrantOutcome {
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
            binary_missing: false,
        },
        Err(error) => GrantOutcome {
            status: 2,
            stdout: String::new(),
            stderr: format!("cua-driver permissions grant failed: {error}"),
            binary_missing: false,
        },
    }
}

/// Validate the configured permission mode + capability manifest path. Bounded mode requires an
/// existing manifest; other modes accept an absent manifest, and reject a configured-but-missing
/// file (fail closed before launching a private daemon).
pub fn capability_manifest_path(
    profile: &Path,
    settings: &ComputerUseSettings,
) -> Result<Option<PathBuf>, String> {
    let raw = settings.capability_manifest.trim();
    if raw.is_empty() {
        if permission_mode(settings) == "bounded" {
            return Err(
                "bounded permission mode requires computer_use.capability_manifest".to_owned(),
            );
        }
        return Ok(None);
    }
    let path = expand_profile_path(profile, raw);
    if !path.is_file() {
        return Err(format!("capability manifest not found: {}", path.display()));
    }
    Ok(Some(path))
}

/// Summary of permission-mode capabilities for status payloads/doctor output.
pub fn permission_capabilities(profile: &Path, settings: &ComputerUseSettings) -> Value {
    let mode = permission_mode(settings);
    let manifest = capability_manifest_path(profile, settings);
    let (manifest_path, manifest_error) = match &manifest {
        Ok(Some(path)) => (Some(path.display().to_string()), None),
        Ok(None) => (None, None),
        Err(error) => (None, Some(error.clone())),
    };
    json!({
        "permission_mode": mode,
        "capability_manifest": manifest_path,
        "capability_manifest_ok": manifest.is_ok(),
        "capability_manifest_error": manifest_error,
        "allow_unsigned_driver": settings.allow_unsigned_driver,
        "can_grant": cfg!(target_os = "macos"),
        "can_run_input": manifest.is_ok(),
        "platform_supported": matches!(platform_name().as_str(), "darwin" | "win32" | "linux"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer_use::driver::{CommandOutput, DriverRunner};
    use std::sync::Mutex;

    struct FakeRunner {
        outputs: Mutex<Vec<(String, Result<CommandOutput, String>)>>,
    }

    impl FakeRunner {
        fn new(entries: Vec<(&str, Result<CommandOutput, String>)>) -> Self {
            Self {
                outputs: Mutex::new(
                    entries
                        .into_iter()
                        .map(|(needle, output)| (needle.to_owned(), output))
                        .collect(),
                ),
            }
        }
    }

    impl DriverRunner for FakeRunner {
        fn run(
            &self,
            _program: &str,
            args: &[&str],
            _timeout: Duration,
            _env: &[(String, String)],
        ) -> Result<CommandOutput, String> {
            let joined = args.join(" ");
            let mut outputs = self.outputs.lock().unwrap();
            let position = outputs
                .iter()
                .position(|(needle, _)| joined.contains(needle))
                .unwrap_or(0);
            let (_, output) = outputs.remove(position);
            output
        }
    }

    fn ok(stdout: &str) -> Result<CommandOutput, String> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        let binary = temp.path().join("cua-driver");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (temp, profile)
    }

    #[test]
    fn status_folds_doctor_and_macos_permissions() {
        let (temp, profile) = fixture();
        let binary = temp.path().join("cua-driver");
        let runner = FakeRunner::new(vec![
            ("--version", ok("cua-driver 0.21.0\n")),
            (
                "doctor --json",
                ok(r#"{"ok":true,"probes":[{"label":"display","status":"ok","message":""}]}"#),
            ),
            (
                "permissions status --json",
                ok(
                    r#"{"accessibility":true,"screen_recording":false,"source":{"bundle_id":"com.trycua.driver"}}"#,
                ),
            ),
        ]);
        let status = computer_use_status(&profile, &runner, Some(&binary.to_string_lossy()));
        assert_eq!(status.platform, platform_name());
        assert!(status.installed);
        assert_eq!(status.version.as_deref(), Some("cua-driver 0.21.0"));
        assert_eq!(status.checks.len(), 1);
        if cfg!(target_os = "macos") {
            assert_eq!(status.accessibility, Some(true));
            assert_eq!(status.screen_recording, Some(false));
            assert_eq!(status.ready, Some(false));
            assert!(status.can_grant);
        } else {
            assert_eq!(status.accessibility, None);
            assert_eq!(status.screen_recording, None);
            assert_eq!(status.ready, Some(true));
        }
        let hint = stale_tcc_grant_hint(&["screen_recording"]);
        assert!(
            hint.contains("tccutil reset ScreenCapture com.trycua.driver"),
            "{hint}"
        );
    }

    #[test]
    fn missing_driver_reports_not_installed_and_capability_manifest_checks() {
        let (temp, profile) = fixture();
        let runner = FakeRunner::new(vec![]);
        let missing = computer_use_status(
            &profile,
            &runner,
            Some(&temp.path().join("absent-driver").to_string_lossy()),
        );
        assert!(!missing.installed);
        assert_eq!(missing.ready, None);

        let mut settings = ComputerUseSettings::default();
        assert!(
            capability_manifest_path(&profile, &settings)
                .unwrap()
                .is_none()
        );
        settings.permission_mode = "bounded".to_owned();
        let error = capability_manifest_path(&profile, &settings).unwrap_err();
        assert!(error.contains("capability_manifest"), "{error}");
        let manifest = profile.join("manifest.json");
        std::fs::write(&manifest, "{}").unwrap();
        settings.capability_manifest = manifest.display().to_string();
        assert_eq!(
            capability_manifest_path(&profile, &settings).unwrap(),
            Some(manifest.clone())
        );
        let caps = permission_capabilities(&profile, &settings);
        assert_eq!(caps["permission_mode"], "bounded");
        assert_eq!(caps["capability_manifest_ok"], true);
        settings.capability_manifest = profile.join("missing.json").display().to_string();
        assert!(capability_manifest_path(&profile, &settings).is_err());
    }

    #[test]
    fn grant_invokes_driver_permissions_grant_and_reports_missing_binary() {
        let (temp, profile) = fixture();
        let binary = temp.path().join("cua-driver");
        let runner = FakeRunner::new(vec![("permissions grant", ok(""))]);
        let outcome = request_permissions_grant(&profile, &runner, Some(&binary.to_string_lossy()));
        assert_eq!(outcome.status, 0);
        assert!(!outcome.binary_missing);
        let missing = request_permissions_grant(
            &profile,
            &runner,
            Some(&temp.path().join("absent-driver").to_string_lossy()),
        );
        assert_eq!(missing.status, 2);
        assert!(missing.binary_missing);
    }
}
