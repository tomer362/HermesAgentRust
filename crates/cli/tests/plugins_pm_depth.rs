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
