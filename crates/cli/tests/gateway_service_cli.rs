use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("HERMES_S6_SCANDIR", home.join("s6"))
        .env_remove("HERMES_MANAGED")
        .env_remove("HERMES_MANAGED_DIR")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

#[test]
fn dry_run_plan_json_covers_every_backend_without_writing() {
    let temporary = TempDir::new().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let state = base.join("home");
    let account_home = base.join("account");
    let _profile = seed(&state);

    for (backend, expected_path) in [
        (
            "systemd",
            account_home.join(".config/systemd/user/hermes-gateway-coder.service"),
        ),
        (
            "launchd",
            account_home.join("Library/LaunchAgents/ai.hermes.gateway-coder.plist"),
        ),
        (
            "windows",
            state.join("profiles/coder/gateway-service/Hermes_Gateway_coder.vbs"),
        ),
        ("s6", account_home.join("s6/gateway-coder/run")),
    ] {
        let output = cli(
            &state,
            &account_home,
            &[
                "gateway",
                "install",
                "--dry-run",
                "--backend",
                backend,
                "--json",
            ],
        );
        assert!(output.status.success(), "{backend}: {}", stderr(&output));
        let value: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(value["dry_run"], true, "{value}");
        assert_eq!(value["plan"]["backend"], backend, "{value}");
        let steps = value["plan"]["steps"].as_array().unwrap();
        let wrote_expected = steps.iter().any(|step| {
            (step["kind"] == "write_file" && step["path"] == expected_path.display().to_string())
                || (backend == "s6"
                    && step["kind"] == "write_file"
                    && step["path"]
                        == account_home
                            .join("s6/gateway-coder/run")
                            .display()
                            .to_string())
        });
        assert!(wrote_expected, "{backend}: {value}");
        assert!(
            !expected_path.exists(),
            "{backend} must not write during dry-run"
        );
    }
    // Config is untouched by dry-run installs.
    assert_eq!(
        std::fs::read_to_string(state.join("profiles/coder/config.yaml")).unwrap(),
        "model:\n  default: test\n"
    );
}

#[test]
fn install_uninstall_dry_run_print_human_plans_and_commands() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let account_home = temporary.path().join("account");
    let _profile = seed(&state);

    let install = cli(
        &state,
        &account_home,
        &["gateway", "install", "--dry-run", "--backend", "systemd"],
    );
    assert!(install.status.success(), "{}", stderr(&install));
    let text = stdout(&install);
    assert!(text.contains("Install systemd service to:"), "{text}");
    assert!(text.contains("systemctl --user daemon-reload"), "{text}");
    assert!(
        text.contains("systemctl --user enable hermes-gateway-coder"),
        "{text}"
    );
    assert!(
        text.contains("Dry run: no files or commands changed."),
        "{text}"
    );

    let uninstall = cli(
        &state,
        &account_home,
        &["gateway", "uninstall", "--dry-run", "--backend", "systemd"],
    );
    assert!(uninstall.status.success(), "{}", stderr(&uninstall));
    let text = stdout(&uninstall);
    assert!(
        text.contains("systemctl --user stop hermes-gateway-coder"),
        "{text}"
    );
    assert!(
        text.contains("systemctl --user disable hermes-gateway-coder"),
        "{text}"
    );
    assert!(text.contains("rm -f"), "{text}");
    assert!(
        text.contains("Dry run: no files or commands changed."),
        "{text}"
    );
}

#[test]
fn windows_dry_run_plan_uses_task_and_launcher_paths() {
    let temporary = TempDir::new().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let state = base.join("home");
    let account_home = base.join("account");
    let profile = seed(&state);
    let output = cli(
        &state,
        &account_home,
        &["gateway", "install", "--dry-run", "--backend", "windows"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(
            &profile
                .join("gateway-service/Hermes_Gateway_coder.vbs")
                .display()
                .to_string()
        ),
        "{text}"
    );
    assert!(
        text.contains("schtasks /Create /F /TN Hermes_Gateway_coder"),
        "{text}"
    );
    assert!(
        text.contains("schtasks /Run /TN Hermes_Gateway_coder"),
        "{text}"
    );
}

#[test]
fn s6_dry_run_plan_registers_slot_in_dynamic_scandir() {
    let temporary = TempDir::new().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let state = base.join("home");
    let account_home = base.join("account");
    let _profile = seed(&state);
    let output = cli(
        &state,
        &account_home,
        &["gateway", "install", "--dry-run", "--backend", "s6"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(
            &account_home
                .join("s6/gateway-coder/run")
                .display()
                .to_string()
        ),
        "{text}"
    );
    assert!(text.contains("/command/s6-svscanctl -a"), "{text}");
    assert!(text.contains("write "), "{text}");
}

#[test]
fn managed_install_refuses_service_mutations() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let account_home = temporary.path().join("account");
    let profile = seed(&state);
    std::fs::write(profile.join(".managed"), "nixos\n").unwrap();

    for arguments in [
        vec!["gateway", "install", "--dry-run"],
        vec!["gateway", "uninstall", "--dry-run"],
        vec!["gateway", "setup", "--install", "--dry-run"],
        vec!["gateway", "setup"],
    ] {
        let output = cli(&state, &account_home, &arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            stderr(&output)
        );
        let text = format!("{}{}", stdout(&output), stderr(&output));
        assert!(text.contains("managed by nixos"), "{arguments:?}: {text}");
        assert!(!text.contains("Dry run: no files"), "{arguments:?}: {text}");
    }
    assert!(!account_home.join(".config").exists());
}

#[test]
fn setup_status_shows_overlay_and_decline_is_recorded_without_install() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let account_home = temporary.path().join("account");
    let profile = seed(&state);

    let status = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["gateway", "setup"])
        .env("HOME", &account_home)
        .env("XDG_CONFIG_HOME", account_home.join(".config"))
        .env("APPDATA", account_home.join("AppData/Roaming"))
        .env("HERMES_S6_SCANDIR", account_home.join("s6"))
        .env("HERMES_BUNDLED_PLUGINS", "/opt/hermes/plugins")
        .env_remove("HERMES_MANAGED")
        .env_remove("HERMES_MANAGED_DIR")
        .output()
        .unwrap();
    assert!(status.status.success(), "{}", stderr(&status));
    let text = stdout(&status);
    assert!(text.contains("Gateway service"), "{text}");
    assert!(text.contains("Installed:   no"), "{text}");
    assert!(
        text.contains("Overlay:") && text.contains("HERMES_BUNDLED_PLUGINS=/opt/hermes/plugins"),
        "{text}"
    );
    assert!(text.contains("hermes gateway setup --install"), "{text}");

    let decline = cli(&state, &account_home, &["gateway", "setup", "--decline"]);
    assert!(decline.status.success(), "{}", stderr(&decline));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("model:\n  default: test"), "{config}");
    assert!(
        config.contains("service_install_choice: decline"),
        "{config}"
    );

    let if_missing = cli(
        &state,
        &account_home,
        &["gateway", "install", "--if-missing", "--dry-run"],
    );
    assert!(if_missing.status.success(), "{}", stderr(&if_missing));
    assert!(
        stdout(&if_missing).contains("Gateway service skipped (declined in setup)"),
        "{}",
        stdout(&if_missing)
    );
}

#[test]
fn setup_dry_run_install_reports_plan_without_recording_consent() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let account_home = temporary.path().join("account");
    let profile = seed(&state);
    let output = cli(
        &state,
        &account_home,
        &[
            "gateway",
            "setup",
            "--install",
            "--dry-run",
            "--backend",
            "launchd",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("ai.hermes.gateway-coder.plist"),
        "{}",
        stdout(&output)
    );
    assert!(!account_home.join("Library/LaunchAgents").exists());
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!config.contains("service_install_choice"), "{config}");
}

#[test]
fn uninstall_refuses_from_inside_a_supervised_gateway() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let account_home = temporary.path().join("account");
    let _profile = seed(&state);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["gateway", "uninstall", "--dry-run", "--backend", "systemd"])
        .env("HOME", &account_home)
        .env("HERMES_SUPERVISED_CHILD", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output)
            .contains("Refusing to uninstall the gateway from inside the gateway process"),
        "{}",
        stderr(&output)
    );
}
