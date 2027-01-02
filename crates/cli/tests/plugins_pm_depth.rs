#![cfg(unix)]
#![forbid(unsafe_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cli_env(state: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

fn write_plugin(dir: &Path, name: &str, extra: &str) {
    fs::create_dir_all(dir).unwrap();
    write_file(
        &dir.join("plugin.yaml"),
        &format!("name: {name}\nversion: 1.0.0\ndescription: {name} test plugin\n{extra}"),
    );
    write_file(&dir.join("__init__.py"), "def register(ctx):\n    pass\n");
}

fn read_config(profile: &Path) -> Value {
    let text = fs::read_to_string(profile.join("config.yaml")).unwrap();
    hermes_config::document::parse_document(&text).unwrap()
}

fn enabled_plugins(profile: &Path) -> Vec<String> {
    let config = read_config(profile);
    config["plugins"]["enabled"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn fake_pm_interpreter(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let script = dir.join("fake-pm.sh");
    let log = dir.join("fake-pm.log");
    let env_log = dir.join("fake-pm.env");
    let log_text = log.to_string_lossy().replace('\'', "'\\''");
    let env_text = env_log.to_string_lossy().replace('\'', "'\\''");
    write_file(
        &script,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log_text}'
env | sort > '{env_text}'
case "$*" in
  *HERMES_PM_VERIFY_JSON*)
    printf '%s\n' 'HERMES_PM_VERIFY_JSON:{{"missing":[],"present":[]}}'
    ;;
  *)
    exit 0
    ;;
esac
"#
        ),
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    (script, log, env_log)
}

#[test]
fn plugins_install_yes_deps_prepares_dependencies_with_safe_env_and_enables() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("dep-plugin");
    write_plugin(
        &plugin,
        "dep-plugin",
        "python_dependencies:\n  - \"demo-pkg>=1,<2\"\n",
    );
    let (script, log, env_log) = fake_pm_interpreter(temp.path());
    let output = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin.to_str().unwrap(),
            "--yes-deps",
            "--enable",
        ],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
            ("FAKE_PM_ENV_LOG", env_log.to_str().unwrap()),
            ("OPENAI_API_KEY", "sk-ambient-secret"),
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(enabled_plugins(&profile).contains(&"dep-plugin".to_owned()));
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("-m pip install"), "{log_text}");
    assert!(log_text.contains("demo-pkg>=1,<2"), "{log_text}");
    let env_text = fs::read_to_string(&env_log).unwrap();
    assert!(!env_text.contains("OPENAI_API_KEY"), "{env_text}");
    assert!(!env_text.contains("sk-ambient-secret"), "{env_text}");
    assert!(env_text.contains("PIP_NO_INPUT=1"), "{env_text}");
    assert!(env_text.contains("PYTHONNOUSERSITE=1"), "{env_text}");
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    let state_json: Value = serde_json::from_str(&state_text).unwrap();
    assert_eq!(
        state_json["owners"]["dep-plugin"]["requirements"],
        serde_json::json!(["demo-pkg>=1,<2"])
    );
}

#[test]
fn plugins_install_non_interactive_deps_without_yes_deps_stays_disabled() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("headless-plugin");
    write_plugin(
        &plugin,
        "headless-plugin",
        "python_dependencies:\n  - \"demo-pkg>=1,<2\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let output = cli_env(
        &state,
        &["plugins", "install", plugin.to_str().unwrap(), "--enable"],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(
        text.contains("dependency install skipped (non-interactive)"),
        "{text}"
    );
    assert!(!enabled_plugins(&profile).contains(&"headless-plugin".to_owned()));
    assert!(!log.exists(), "PM interpreter must not run without consent");
}

#[test]
fn plugins_install_rejects_direct_url_python_dependency_without_running_pm() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("bad-dep-plugin");
    write_plugin(
        &plugin,
        "bad-dep-plugin",
        "python_dependencies:\n  - \"bad @ https://example.invalid/bad.whl\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let output = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin.to_str().unwrap(),
            "--yes-deps",
            "--enable",
        ],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("admission refused"), "{text}");
    assert!(text.contains("direct URL"), "{text}");
    assert!(!enabled_plugins(&profile).contains(&"bad-dep-plugin".to_owned()));
    assert!(!log.exists());
}

#[test]
fn plugins_update_yes_deps_admits_new_requirements() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("updatable");
    write_plugin(&plugin, "updatable", "");
    let installed = cli_env(
        &state,
        &["plugins", "install", plugin.to_str().unwrap(), "--enable"],
        &[],
    );
    assert!(installed.status.success(), "{}", stderr(&installed));
    assert!(enabled_plugins(&profile).contains(&"updatable".to_owned()));

    write_plugin(
        &plugin,
        "updatable",
        "python_dependencies:\n  - \"new-dep>=2,<3\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let updated = cli_env(
        &state,
        &["plugins", "update", "updatable", "--yes-deps"],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        updated.status.success(),
        "{}\n{}",
        stdout(&updated),
        stderr(&updated)
    );
    assert!(enabled_plugins(&profile).contains(&"updatable".to_owned()));
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("new-dep>=2,<3"), "{log_text}");
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    assert!(state_text.contains("new-dep>=2,<3"), "{state_text}");
}

#[test]
fn plugins_update_without_yes_deps_disables_plugin_on_new_dependencies() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("updatable-headless");
    write_plugin(&plugin, "updatable-headless", "");
    let installed = cli_env(
        &state,
        &["plugins", "install", plugin.to_str().unwrap(), "--enable"],
        &[],
    );
    assert!(installed.status.success(), "{}", stderr(&installed));
    write_plugin(
        &plugin,
        "updatable-headless",
        "python_dependencies:\n  - \"new-dep>=2,<3\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let updated = cli_env(
        &state,
        &["plugins", "update", "updatable-headless"],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        updated.status.success(),
        "{}\n{}",
        stdout(&updated),
        stderr(&updated)
    );
    assert!(!enabled_plugins(&profile).contains(&"updatable-headless".to_owned()));
    assert!(!log.exists(), "no PM execution without --yes-deps");
    assert!(
        stderr(&updated).contains("--yes-deps"),
        "{}",
        stderr(&updated)
    );
}

#[test]
fn plugins_doctor_reports_python_dependency_admission_refusals() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let _profile = seed(&state);
    let plugin = temp.path().join("doctor-bad-deps");
    write_plugin(
        &plugin,
        "doctor-bad-deps",
        "python_dependencies:\n  - \"bad @ https://example.invalid/bad.whl\"\n",
    );
    let script = temp.path().join("doctor-python.sh");
    write_file(
        &script,
        r#"#!/bin/sh
case "$4" in
  HERMES_VALIDATE_JSON:) printf '%s\n' 'HERMES_VALIDATE_JSON:{"tools":[],"hooks":[]}' ;;
  *) printf '%s\n' 'HERMES_PLUGIN_DEPS_JSON:{"missing":[]}' ;;
esac
"#,
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let output = cli_env(
        &state,
        &["plugins", "doctor", plugin.to_str().unwrap(), "--ci"],
        &[("HERMES_PLUGIN_PYTHON", script.to_str().unwrap())],
    );
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("Python dependency admission refused"),
        "{text}"
    );
    assert!(text.contains("direct URL"), "{text}");
}

#[test]
fn hermes_pm_plan_install_remove_admit_verify_gates_and_fake_runner() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let envs = [
        ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
        ("FAKE_PM_LOG", log.to_str().unwrap()),
    ];

    let plan = cli_env(
        &state,
        &["pm", "plan", "--package", "demo-pkg>=1,<2", "--json"],
        &envs,
    );
    assert!(plan.status.success(), "{}", stderr(&plan));
    let plan_json: Value = serde_json::from_str(&stdout(&plan)).unwrap();
    assert_eq!(plan_json["action"], "plan", "{plan_json}");
    assert_eq!(plan_json["needs_network"], true, "{plan_json}");
    assert_eq!(plan_json["steps"][0]["id"], "install_requirements");
    assert!(!log.exists(), "plan must not execute PM commands");

    let unconfirmed = cli_env(
        &state,
        &["pm", "install", "--package", "demo-pkg>=1,<2"],
        &envs,
    );
    assert!(!unconfirmed.status.success());
    let text = stderr(&unconfirmed) + &stdout(&unconfirmed);
    assert!(text.contains("confirmation"), "{text}");
    assert!(!log.exists());

    let offline = cli_env(
        &state,
        &[
            "pm",
            "install",
            "--package",
            "demo-pkg>=1,<2",
            "--yes",
            "--offline",
        ],
        &envs,
    );
    assert!(!offline.status.success());
    let text = stderr(&offline) + &stdout(&offline);
    assert!(text.contains("network is disabled"), "{text}");
    assert!(!log.exists());

    let installed = cli_env(
        &state,
        &["pm", "install", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("-m pip install"), "{log_text}");
    assert!(log_text.contains("demo-pkg>=1,<2"), "{log_text}");
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    assert!(state_text.contains("demo-pkg>=1,<2"), "{state_text}");

    let verified = cli_env(
        &state,
        &["pm", "verify", "--package", "demo-pkg>=1,<2", "--json"],
        &envs,
    );
    assert!(
        verified.status.success(),
        "{}\n{}",
        stdout(&verified),
        stderr(&verified)
    );
    let verify_json: Value = serde_json::from_str(&stdout(&verified)).unwrap();
    assert_eq!(
        verify_json["executed_steps"],
        serde_json::json!(["verify_requirements"])
    );

    let admitted = cli_env(
        &state,
        &["pm", "admit", "--package", "demo-pkg>=1,<2", "--json"],
        &envs,
    );
    assert!(admitted.status.success(), "{}", stderr(&admitted));
    let admit_json: Value = serde_json::from_str(&stdout(&admitted)).unwrap();
    assert_eq!(admit_json["admitted"], true, "{admit_json}");

    let refused = cli_env(
        &state,
        &[
            "pm",
            "admit",
            "--package",
            "pkg @ https://example.invalid/pkg.whl",
        ],
        &envs,
    );
    assert!(!refused.status.success());
    let text = stderr(&refused) + &stdout(&refused);
    assert!(text.contains("direct URL"), "{text}");

    let removed = cli_env(
        &state,
        &["pm", "remove", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(
        removed.status.success(),
        "{}\n{}",
        stdout(&removed),
        stderr(&removed)
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("-m pip uninstall"), "{log_text}");
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    let state_json: Value = serde_json::from_str(&state_text).unwrap();
    assert!(state_json["owners"]["cli"].is_null(), "{state_json}");
}

#[test]
fn hermes_pm_list_update_uninstall_and_lock_hash_edges() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let (script, log, env_log) = fake_pm_interpreter(temp.path());
    let envs = [
        ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
        ("FAKE_PM_LOG", log.to_str().unwrap()),
        ("FAKE_PM_ENV_LOG", env_log.to_str().unwrap()),
    ];

    let installed = cli_env(
        &state,
        &["pm", "install", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let env_text = fs::read_to_string(&env_log).unwrap();
    assert!(
        env_text.contains("PIP_CACHE_DIR=") && env_text.contains("cache/pm/pip"),
        "{env_text}"
    );
    let second = cli_env(
        &state,
        &["pm", "install", "--package", "other-pkg==1", "--yes"],
        &envs,
    );
    assert!(second.status.success(), "{}", stderr(&second));

    let listed = cli_env(&state, &["pm", "list", "--json"], &envs);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let listed_json: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert_eq!(
        listed_json["cli"]["requirements"],
        serde_json::json!(["demo-pkg>=1,<2", "other-pkg==1"]),
        "{listed_json}"
    );
    let hash = listed_json["cli"]["requirements_hash"].as_str().unwrap();
    assert_eq!(hash.len(), 64, "{hash}");
    assert_eq!(listed_json["cli"]["verified"], true, "{listed_json}");

    let state_json: Value =
        serde_json::from_str(&fs::read_to_string(profile.join("pm/state.json")).unwrap()).unwrap();
    assert_eq!(state_json["owners"]["cli"]["requirements_hash"], hash);
    let lock_json: Value =
        serde_json::from_str(&fs::read_to_string(profile.join("pm/lock.json")).unwrap()).unwrap();
    assert_eq!(lock_json["version"], 1);
    assert_eq!(lock_json["owners"]["cli"]["requirements_hash"], hash);
    assert_eq!(
        lock_json["owners"]["cli"]["requirements"],
        serde_json::json!(["demo-pkg>=1,<2", "other-pkg==1"])
    );

    let updated = cli_env(
        &state,
        &["pm", "update", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(
        updated.status.success(),
        "{}\n{}",
        stdout(&updated),
        stderr(&updated)
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("--upgrade"), "{log_text}");

    let partial = cli_env(
        &state,
        &["pm", "remove", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(partial.status.success(), "{}", stderr(&partial));
    let remaining: Value =
        serde_json::from_str(&fs::read_to_string(profile.join("pm/lock.json")).unwrap()).unwrap();
    assert_eq!(
        remaining["owners"]["cli"]["requirements"],
        serde_json::json!(["other-pkg==1"]),
        "{remaining}"
    );

    let removed = cli_env(
        &state,
        &["pm", "uninstall", "--package", "other-pkg==1", "--yes"],
        &envs,
    );
    assert!(
        removed.status.success(),
        "{}\n{}",
        stdout(&removed),
        stderr(&removed)
    );
    let emptied: Value =
        serde_json::from_str(&fs::read_to_string(profile.join("pm/lock.json")).unwrap()).unwrap();
    assert!(emptied["owners"].get("cli").is_none(), "{emptied}");
    let listed = cli_env(&state, &["pm", "list"], &envs);
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert!(stdout(&listed).contains("No PM-managed requirements recorded."));
}

fn fake_npm(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let script = dir.join("fake-npm.sh");
    let log = dir.join("fake-npm.log");
    let env_log = dir.join("fake-npm.env");
    let log_text = log.to_string_lossy().replace('\'', "'\\''");
    let env_text = env_log.to_string_lossy().replace('\'', "'\\''");
    write_file(
        &script,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log_text}'
env | sort > '{env_text}'
exit 0
"#
        ),
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    (script, log, env_log)
}

#[test]
fn hermes_pm_receipts_status_doctor_and_gc_edges() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let envs = [
        ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
        ("FAKE_PM_LOG", log.to_str().unwrap()),
    ];

    let installed = cli_env(
        &state,
        &["pm", "install", "--package", "demo-pkg>=1,<2", "--yes"],
        &envs,
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let status = cli_env(&state, &["pm", "status"], &envs);
    assert!(status.status.success(), "{}", stderr(&status));
    let receipt: Value = serde_json::from_str(&stdout(&status)).unwrap();
    assert_eq!(receipt["schema"], 1, "{receipt}");
    assert_eq!(receipt["kind"], "sync");
    assert_eq!(receipt["action"], "install");
    assert_eq!(receipt["plugin"], "cli");
    assert_eq!(receipt["outcome"], "ok");
    assert_eq!(receipt["exit_code"], 0);
    assert_eq!(receipt["steps"][0]["name"], "install_requirements");
    assert_eq!(receipt["steps"][1]["name"], "verify_requirements");
    let receipts_dir = profile.join("logs/update_receipts");
    assert!(receipts_dir.join("latest.json").is_file());
    assert!(
        fs::read_dir(&receipts_dir)
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().starts_with("pm_"))
    );

    let doctor = cli_env(&state, &["pm", "doctor", "--json"], &envs);
    assert!(
        doctor.status.success(),
        "{}\n{}",
        stdout(&doctor),
        stderr(&doctor)
    );
    let report: Value = serde_json::from_str(&stdout(&doctor)).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["owners"], 1);
    assert_eq!(report["lock_owners"], 1);
    assert_eq!(report["state_present"], true);
    assert_eq!(report["lock_present"], true);

    let temp_file = profile.join("pm/.state.99.1.tmp");
    write_file(&temp_file, "partial");
    let denied_gc = cli_env(&state, &["pm", "gc"], &envs);
    assert!(!denied_gc.status.success());
    assert!(
        (stderr(&denied_gc) + &stdout(&denied_gc)).contains("confirmation"),
        "{}",
        stderr(&denied_gc)
    );
    assert!(temp_file.is_file());
    let gc = cli_env(&state, &["pm", "gc", "--yes", "--json"], &envs);
    assert!(gc.status.success(), "{}\n{}", stdout(&gc), stderr(&gc));
    let gc_json: Value = serde_json::from_str(&stdout(&gc)).unwrap();
    assert_eq!(gc_json["removed_temp_files"].as_array().unwrap().len(), 1);
    assert_eq!(gc_json["owners"], 1);
    assert!(!temp_file.exists());
    let doctor = cli_env(&state, &["pm", "doctor"], &envs);
    assert!(doctor.status.success(), "{}", stderr(&doctor));

    // A tampered lock makes doctor fail with a machine-readable finding.
    let lock_path = profile.join("pm/lock.json");
    let mut lock: Value = serde_json::from_str(&fs::read_to_string(&lock_path).unwrap()).unwrap();
    lock["owners"]["cli"]["requirements"] = serde_json::json!(["tampered>=1"]);
    write_file(&lock_path, &serde_json::to_string_pretty(&lock).unwrap());
    let bad_doctor = cli_env(&state, &["pm", "doctor", "--json"], &envs);
    assert!(!bad_doctor.status.success());
    let report: Value = serde_json::from_str(&stdout(&bad_doctor)).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert!(
        report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["code"] == "lock_state_mismatch"),
        "{report}"
    );

    // A gated refusal still writes a receipt describing the refusal.
    let refused = cli_env(
        &state,
        &[
            "pm",
            "install",
            "--package",
            "offline-pkg>=1,<2",
            "--yes",
            "--offline",
        ],
        &envs,
    );
    assert!(!refused.status.success());
    let refused_status = cli_env(&state, &["pm", "status"], &envs);
    let receipt: Value = serde_json::from_str(&stdout(&refused_status)).unwrap();
    assert_eq!(receipt["outcome"], "refused", "{receipt}");
    assert_eq!(receipt["exit_code"], 1);
    assert_eq!(receipt["refusal"]["code"], "network_disabled");
}

#[test]
fn plugins_install_pyproject_package_installs_package_with_fake_pm() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("pyproject-plugin");
    write_plugin(&plugin, "pyproject-plugin", "");
    write_file(
        &plugin.join("pyproject.toml"),
        "[project]\nname = \"demo-pyproject-plugin\"\nversion = \"0.1.0\"\n\n[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let output = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin.to_str().unwrap(),
            "--yes-deps",
            "--enable",
        ],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    assert!(enabled_plugins(&profile).contains(&"pyproject-plugin".to_owned()));
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("-m pip install"), "{log_text}");
    assert!(log_text.contains("--no-deps"), "{log_text}");
    assert!(
        log_text.contains(&format!(
            "profiles{}coder{}plugins{}pyproject-plugin",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        )),
        "{log_text}"
    );
    let receipt: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("logs/update_receipts/latest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["action"], "install");
    assert_eq!(receipt["outcome"], "ok");
    assert_eq!(receipt["steps"][0]["name"], "install_plugin_package");
}

#[test]
fn plugins_install_node_sidecar_requires_consent_and_runs_npm_ci() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let (npm, npm_log, npm_env) = fake_npm(temp.path());
    let npm_envs = [
        ("HERMES_PM_NPM", npm.to_str().unwrap()),
        ("FAKE_NPM_LOG", npm_log.to_str().unwrap()),
        ("FAKE_NPM_ENV_LOG", npm_env.to_str().unwrap()),
        ("OPENAI_API_KEY", "sk-ambient-secret"),
    ];

    let plugin = temp.path().join("node-plugin");
    write_plugin(&plugin, "node-plugin", "");
    write_file(&plugin.join("package.json"), "{\"name\":\"node-plugin\"}\n");
    write_file(&plugin.join("package-lock.json"), "{}\n");
    let skipped = cli_env(
        &state,
        &["plugins", "install", plugin.to_str().unwrap(), "--enable"],
        &npm_envs,
    );
    assert!(
        skipped.status.success(),
        "{}\n{}",
        stdout(&skipped),
        stderr(&skipped)
    );
    assert!(
        !npm_log.exists(),
        "Node sidecar must not run without consent: {}",
        fs::read_to_string(&npm_log).unwrap_or_default()
    );

    let installed = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin.to_str().unwrap(),
            "--force",
            "--yes-node",
        ],
        &npm_envs,
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let log_text = fs::read_to_string(&npm_log).unwrap();
    assert!(log_text.contains("ci --no-audit --no-fund"), "{log_text}");
    let env_text = fs::read_to_string(&npm_env).unwrap();
    assert!(env_text.contains("NPM_CONFIG_CACHE="), "{env_text}");
    assert!(env_text.contains("cache/pm/npm"), "{env_text}");
    assert!(!env_text.contains("OPENAI_API_KEY"), "{env_text}");
    assert!(!env_text.contains("sk-ambient-secret"), "{env_text}");
    let receipt: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("logs/update_receipts/latest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["action"], "node", "{receipt}");
    assert_eq!(receipt["outcome"], "ok");

    // Without a lockfile the sidecar uses `npm install`.
    let plugin_no_lock = temp.path().join("node-plugin-install");
    write_plugin(&plugin_no_lock, "node-plugin-install", "");
    write_file(
        &plugin_no_lock.join("package.json"),
        "{\"name\":\"node-plugin-install\"}\n",
    );
    let installed = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin_no_lock.to_str().unwrap(),
            "--yes-node",
        ],
        &npm_envs,
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let log_text = fs::read_to_string(&npm_log).unwrap();
    assert!(
        log_text.contains("install --no-audit --no-fund"),
        "{log_text}"
    );
}

#[test]
fn plugins_update_refreshes_node_sidecar_with_yes_node() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("node-plugin");
    write_plugin(&plugin, "node-plugin", "");
    write_file(&plugin.join("package.json"), "{\"name\":\"node-plugin\"}\n");
    write_file(&plugin.join("package-lock.json"), "{}\n");
    let installed = cli_env(
        &state,
        &["plugins", "install", plugin.to_str().unwrap(), "--enable"],
        &[],
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );

    let npm = temp.path().join("fake-npm.sh");
    let npm_log = temp.path().join("fake-npm.log");
    let npm_env_log = temp.path().join("fake-npm.env");
    let log_text = npm_log.to_string_lossy().replace('\'', "'\\''");
    let env_text = npm_env_log.to_string_lossy().replace('\'', "'\\''");
    write_file(
        &npm,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log_text}'
env | sort > '{env_text}'
exit 0
"#
        ),
    );
    let mut permissions = fs::metadata(&npm).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&npm, permissions).unwrap();

    // Update the source so the local-source update publishes a new revision.
    write_file(
        &plugin.join("plugin.yaml"),
        "name: node-plugin\nversion: 1.0.1\ndescription: node plugin test\n",
    );
    write_file(&plugin.join("notes.md"), "updated\n");
    let envs = [
        ("HERMES_PM_NPM", npm.to_str().unwrap()),
        ("FAKE_NPM_LOG", npm_log.to_str().unwrap()),
        ("FAKE_NPM_ENV_LOG", npm_env_log.to_str().unwrap()),
    ];
    let skipped = cli_env(&state, &["plugins", "update", "node-plugin"], &envs);
    assert!(
        skipped.status.success(),
        "{}\n{}",
        stdout(&skipped),
        stderr(&skipped)
    );
    assert!(
        stderr(&skipped).contains("--yes-node"),
        "{}",
        stderr(&skipped)
    );
    assert!(!npm_log.exists(), "npm must not run without consent");

    write_file(
        &plugin.join("plugin.yaml"),
        "name: node-plugin\nversion: 1.0.2\ndescription: node plugin test\n",
    );
    let updated = cli_env(
        &state,
        &["plugins", "update", "node-plugin", "--yes-node"],
        &envs,
    );
    assert!(
        updated.status.success(),
        "{}\n{}",
        stdout(&updated),
        stderr(&updated)
    );
    let log_text = fs::read_to_string(&npm_log).unwrap();
    assert!(log_text.contains("ci --no-audit --no-fund"), "{log_text}");
    let env_text = fs::read_to_string(&npm_env_log).unwrap();
    assert!(env_text.contains("NPM_CONFIG_CACHE="), "{env_text}");
    assert!(env_text.contains("NPM_CONFIG_AUDIT=false"), "{env_text}");
    assert!(enabled_plugins(&profile).contains(&"node-plugin".to_owned()));
}

#[test]
fn plugins_remove_uninstalls_recorded_pyproject_package() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    let plugin = temp.path().join("pkg-cli");
    write_plugin(&plugin, "pkg-cli", "");
    write_file(
        &plugin.join("pyproject.toml"),
        "[project]\nname = \"demo-cli-pkg\"\nversion = \"0.1.0\"\n\n[build-system]\nrequires = [\"setuptools\"]\nbuild-backend = \"setuptools.build_meta\"\n",
    );
    let (script, log, _env_log) = fake_pm_interpreter(temp.path());
    let installed = cli_env(
        &state,
        &[
            "plugins",
            "install",
            plugin.to_str().unwrap(),
            "--yes-deps",
            "--enable",
        ],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        installed.status.success(),
        "{}\n{}",
        stdout(&installed),
        stderr(&installed)
    );
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    let state_json: Value = serde_json::from_str(&state_text).unwrap();
    assert_eq!(
        state_json["owners"]["pkg-cli"]["plugin_package"], "demo-cli-pkg",
        "{state_json}"
    );

    let removed = cli_env(
        &state,
        &["plugins", "remove", "pkg-cli"],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
        ],
    );
    assert!(
        removed.status.success(),
        "{}\n{}",
        stdout(&removed),
        stderr(&removed)
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains("-m pip uninstall -y demo-cli-pkg"),
        "{log_text}"
    );
    let state_text = fs::read_to_string(profile.join("pm/state.json")).unwrap();
    let state_json: Value = serde_json::from_str(&state_text).unwrap();
    assert!(state_json["owners"]["pkg-cli"].is_null(), "{state_json}");
}

#[test]
fn pm_config_mirror_and_release_age_policy_apply_to_commands() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let profile = seed(&state);
    write_file(
        &profile.join("config.yaml"),
        "plugins:\n  pm:\n    index_url: https://mirror.example/simple\n    extra_index_url: https://extra.example/simple\n    trusted_host: mirror.example\n    release_age_days: 7\n",
    );
    let (script, log, env_log) = fake_pm_interpreter(temp.path());
    let output = cli_env(
        &state,
        &["pm", "install", "--package", "demo-pkg>=1,<2", "--yes"],
        &[
            ("HERMES_PM_INTERPRETER", script.to_str().unwrap()),
            ("FAKE_PM_LOG", log.to_str().unwrap()),
            ("FAKE_PM_ENV_LOG", env_log.to_str().unwrap()),
            ("OPENAI_API_KEY", "sk-ambient-secret"),
        ],
    );
    assert!(
        output.status.success(),
        "{}\n{}",
        stdout(&output),
        stderr(&output)
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("--uploaded-prior-to="), "{log_text}");
    let env_text = fs::read_to_string(&env_log).unwrap();
    assert!(
        env_text.contains("PIP_INDEX_URL=https://mirror.example/simple"),
        "{env_text}"
    );
    assert!(
        env_text.contains("PIP_EXTRA_INDEX_URL=https://extra.example/simple"),
        "{env_text}"
    );
    assert!(
        env_text.contains("PIP_TRUSTED_HOST=mirror.example"),
        "{env_text}"
    );
    assert!(!env_text.contains("OPENAI_API_KEY"), "{env_text}");

    let disabled = cli_env(
        &state,
        &["pm", "plan", "--package", "demo-pkg>=1,<2", "--json"],
        &[("HERMES_PM_RELEASE_AGE_DAYS", "0")],
    );
    assert!(disabled.status.success(), "{}", stderr(&disabled));
    let plan: Value = serde_json::from_str(&stdout(&disabled)).unwrap();
    assert!(
        !plan["steps"][0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg
                .as_str()
                .is_some_and(|arg| arg.starts_with("--uploaded-prior-to"))),
        "{plan}"
    );
}
