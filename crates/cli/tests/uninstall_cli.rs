use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

fn user_home(state: &Path) -> std::path::PathBuf {
    let home = state
        .parent()
        .map(|parent| parent.join("user-home"))
        .unwrap_or_else(|| state.join("user-home"));
    let _ = std::fs::create_dir_all(&home);
    home
}

fn cli_env(command: &mut Command, home: &Path) {
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("APPDATA", home.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", home.join("AppData").join("Local"));
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    let home = user_home(state);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.arg("--state-dir").arg(state).args(arguments);
    cli_env(&mut command, &home);
    command.output().unwrap()
}

fn cli_profile(state: &Path, profile: &str, arguments: &[&str]) -> Output {
    let home = user_home(state);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments);
    cli_env(&mut command, &home);
    command.output().unwrap()
}

fn cli_default(state: &Path, arguments: &[&str]) -> Output {
    cli_profile(state, "default", arguments)
}

fn cli_home_env(state: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let home = user_home(state);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.arg("--state-dir").arg(state).args(arguments);
    cli_env(&mut command, &home);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn mentions_path(text: &str, path: &Path) -> bool {
    let mut candidates = vec![path.display().to_string()];
    if let Ok(canonical) = std::fs::canonicalize(path) {
        candidates.push(canonical.display().to_string());
        let raw = canonical.to_string_lossy();
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            candidates.push(stripped.to_owned());
        }
    }
    candidates.iter().any(|candidate| text.contains(candidate))
}

fn cli_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let home = user_home(state);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cli_env(&mut command, &home);
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed_home(state: &Path) {
    std::fs::create_dir_all(state.join("cron")).unwrap();
    std::fs::create_dir_all(state.join("skills/demo")).unwrap();
    std::fs::create_dir_all(state.join("profiles/coder/skills/demo")).unwrap();
    std::fs::create_dir_all(state.join("profiles/other")).unwrap();
    std::fs::create_dir_all(state.join("tools")).unwrap();
    std::fs::write(state.join("config.yaml"), "model:\n  default: safe-model\n").unwrap();
    std::fs::write(state.join(".env"), "KEY=value\n").unwrap();
    std::fs::write(state.join("cron/jobs.json"), "{}").unwrap();
    std::fs::write(state.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    std::fs::write(
        state.join("profiles/coder/config.yaml"),
        "model:\n  default: coder\n",
    )
    .unwrap();
    std::fs::write(state.join("profiles/coder/.env"), "KEY=coder\n").unwrap();
    std::fs::write(
        state.join("profiles/coder/skills/demo/SKILL.md"),
        "# Coder\n",
    )
    .unwrap();
    std::fs::write(
        state.join("profiles/other/config.yaml"),
        "model:\n  default: other\n",
    )
    .unwrap();
    std::fs::write(state.join("tools/runtime.bin"), "keep").unwrap();
}

#[test]
fn dry_run_prints_a_plan_without_mutating_and_full_uninstall_preserves_named_profiles() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);

    let dry = cli(&state, &["uninstall", "--full", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let text = stdout(&dry);
    assert!(
        text.contains("Dry run: no files, services, or environment entries will be changed."),
        "{text}"
    );
    assert!(text.contains(&state.display().to_string()), "{text}");
    assert!(
        text.contains(&state.join("profiles").join("coder").display().to_string()),
        "{text}"
    );
    assert!(state.join("config.yaml").is_file());
    assert!(state.join(".env").is_file());
    assert!(state.join("profiles/coder/config.yaml").is_file());

    let full = cli(&state, &["uninstall", "--full", "--yes"]);
    assert!(full.status.success(), "{}", stderr(&full));
    let text = stdout(&full);
    assert!(text.contains("Uninstall Complete!"), "{text}");
    assert!(!state.join("config.yaml").exists());
    assert!(!state.join(".env").exists());
    assert!(!state.join("cron").exists());
    assert!(!state.join("skills").exists());
    // Named profiles survive a default full uninstall.
    assert!(state.join("profiles/coder/config.yaml").is_file());
    assert!(state.join("profiles/other/config.yaml").is_file());
    assert!(!state.join("tools").exists());

    let remove_all = cli(
        &state,
        &["uninstall", "--full", "--remove-profiles", "--yes"],
    );
    assert!(remove_all.status.success(), "{}", stderr(&remove_all));
    assert!(!state.join("profiles").exists());
    assert!(!state.exists());
}

#[test]
fn data_uninstall_removes_only_the_selected_profile_data() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);

    let dry = cli_profile(&state, "coder", &["uninstall", "--data", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(stdout(&dry).contains("Dry run"), "{}", stdout(&dry));
    assert!(state.join("profiles/coder/config.yaml").is_file());
    assert!(state.join("profiles/coder/.env").is_file());

    let data = cli_profile(&state, "coder", &["uninstall", "--data", "--yes"]);
    assert!(data.status.success(), "{}", stderr(&data));
    let text = stdout(&data);
    assert!(text.contains("Data-only removal"), "{text}");
    assert!(!state.join("profiles/coder/config.yaml").exists());
    assert!(!state.join("profiles/coder/.env").exists());
    assert!(!state.join("profiles/coder/skills").exists());
    assert!(state.join("profiles/coder/.hermes-data-removed").is_file());
    // Sibling profile and the default home remain intact.
    assert!(state.join("profiles/other/config.yaml").is_file());
    assert!(state.join("config.yaml").is_file());
    assert!(state.join(".env").is_file());
    assert!(state.join("tools/runtime.bin").is_file());

    // Default home data-only keeps named profiles and shared tooling.
    std::fs::write(state.join("active_profile"), "coder\n").unwrap();
    let default_data = cli_default(&state, &["uninstall", "--data", "--yes"]);
    assert!(default_data.status.success(), "{}", stderr(&default_data));
    assert!(!state.join("config.yaml").exists());
    assert!(!state.join("cron").exists());
    assert!(state.join("profiles/other/config.yaml").is_file());
    assert!(state.join("tools/runtime.bin").is_file());
    assert!(state.join("active_profile").is_file());
}

#[test]
fn destructive_uninstall_requires_typed_yes_confirmation() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);

    let cancelled = cli_stdin(&state, &["uninstall", "--full"], "no\n");
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    let text = stdout(&cancelled);
    assert!(text.contains("Type 'yes' to confirm:"), "{text}");
    assert!(text.contains("Uninstall cancelled."), "{text}");
    assert!(state.join("config.yaml").is_file());
    assert!(state.join(".env").is_file());

    // Keep-data default interactive choice 1 keeps data too.
    let keep = cli_stdin(&state, &["uninstall"], "1\nyes\n");
    assert!(keep.status.success(), "{}", stderr(&keep));
    assert!(
        stdout(&keep).contains("Uninstall Complete!"),
        "{}",
        stdout(&keep)
    );
    assert!(state.join("config.yaml").is_file());

    let confirmed = cli_stdin(&state, &["uninstall", "--full"], "yes\n");
    assert!(confirmed.status.success(), "{}", stderr(&confirmed));
    assert!(
        stdout(&confirmed).contains("Uninstall Complete!"),
        "{}",
        stdout(&confirmed)
    );
    assert!(!state.join("config.yaml").exists());
    assert!(state.join("profiles/coder/config.yaml").is_file());
}

#[test]
fn guard_refuses_non_hermes_home_and_supports_gui_summary() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("not-hermes");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "name: app\nversion: 2\n").unwrap();
    std::fs::write(state.join("notes.txt"), "keep").unwrap();

    let refused = cli(&state, &["uninstall", "--full", "--yes"]);
    assert!(!refused.status.success());
    let text = format!("{}{}", stdout(&refused), stderr(&refused));
    assert!(text.contains("refusing to remove"), "{text}");
    assert!(state.join("notes.txt").is_file());
    assert!(state.join("config.yaml").is_file());

    let hermes = temporary.path().join("hermes");
    seed_home(&hermes);
    let summary = cli(&hermes, &["uninstall", "--gui-summary"]);
    assert!(summary.status.success(), "{}", stderr(&summary));
    let parsed: serde_json::Value = serde_json::from_str(stdout(&summary).trim()).unwrap();
    assert_eq!(parsed["gui_installed"], serde_json::json!(false));
    assert_eq!(parsed["agent_installed"], serde_json::json!(true));
    assert_eq!(parsed["profiles"], serde_json::json!(["coder", "other"]));

    let gui = cli(&hermes, &["uninstall", "--gui"]);
    assert!(gui.status.success());
    assert!(stdout(&gui).contains("No Hermes Chat GUI installation was found."));

    // Conflicting modes are rejected by clap before any dispatch.
    let conflicting = cli(&hermes, &["uninstall", "--data", "--full", "--yes"]);
    assert!(!conflicting.status.success());
    assert!(hermes.join("config.yaml").is_file());
}

#[cfg(unix)]
#[test]
fn guard_refuses_a_linked_home_or_a_home_containing_the_user_home() {
    let temporary = TempDir::new().unwrap();
    let real = temporary.path().join("real");
    seed_home(&real);
    let link = temporary.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let refused = cli(&link, &["uninstall", "--full", "--yes"]);
    assert!(!refused.status.success());
    assert!(format!("{}{}", stdout(&refused), stderr(&refused)).contains("refusing to remove"));
    assert!(real.join("config.yaml").is_file());

    let home = temporary.path().join("user-home");
    seed_home(&home);
    let refused = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&home)
        .args(["uninstall", "--full", "--yes"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let text = format!("{}{}", stdout(&refused), stderr(&refused));
    assert!(text.contains("contains your home folder"), "{text}");
    assert!(home.join("config.yaml").is_file());
}

#[test]
fn cleanup_removes_wrappers_shell_path_cache_services_and_respects_dry_run() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    std::fs::create_dir_all(home.join(".cache/hermes")).unwrap();
    std::fs::create_dir_all(home.join(".local/share/hermes")).unwrap();
    let launch_agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&launch_agents).unwrap();
    std::fs::write(
        launch_agents.join("ai.hermes.gateway.plist"),
        format!("<plist>{}</plist>", state.display()),
    )
    .unwrap();
    std::fs::write(
        launch_agents.join("ai.hermes.gateway-work.plist"),
        format!("<plist>{}</plist>", state.display()),
    )
    .unwrap();
    std::fs::write(
        launch_agents.join("io.nousresearch.hermes-agent.gateway.plist"),
        format!("<plist>{}</plist>", state.display()),
    )
    .unwrap();
    std::fs::write(launch_agents.join("com.other.agent.plist"), "<plist/>").unwrap();
    std::fs::write(
        home.join(".local/bin/hermes"),
        "#!/bin/sh\nexec python -m hermes_cli.main \"$@\"\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".bashrc"),
        "# Hermes Agent\nexport PATH=\"$HOME/.local/bin:$PATH\"\nexport KEEP=1\n",
    )
    .unwrap();
    std::fs::write(home.join(".cache/hermes/state"), "cache").unwrap();
    std::fs::write(home.join(".local/share/hermes/data"), "data").unwrap();
    let runner_log = temporary.path().join("service-runner.log");
    let log_env = runner_log.to_string_lossy().into_owned();

    let dry = cli_home_env(
        &state,
        &["uninstall", "--full", "--dry-run"],
        &[("HERMES_FAKE_SERVICE_RUNNER", &log_env)],
    );
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(launch_agents.join("ai.hermes.gateway.plist").is_file());
    assert!(home.join(".local/bin/hermes").is_file());
    assert!(home.join(".cache/hermes").exists());
    assert!(!runner_log.exists());

    let full = cli_home_env(
        &state,
        &["uninstall", "--full", "--yes"],
        &[("HERMES_FAKE_SERVICE_RUNNER", &log_env)],
    );
    assert!(full.status.success(), "{}", stderr(&full));
    let text = stdout(&full);
    assert!(text.contains("Uninstall Complete!"), "{text}");
    assert!(!launch_agents.join("ai.hermes.gateway.plist").exists());
    assert!(!launch_agents.join("ai.hermes.gateway-work.plist").exists());
    assert!(
        !launch_agents
            .join("io.nousresearch.hermes-agent.gateway.plist")
            .exists()
    );
    assert!(launch_agents.join("com.other.agent.plist").exists());
    let calls = std::fs::read_to_string(&runner_log).unwrap();
    assert!(calls.contains("launchctl bootout gui/"), "{calls}");
    assert!(calls.contains("launchctl unload"), "{calls}");
    assert!(!home.join(".local/bin/hermes").exists());
    let bashrc = std::fs::read_to_string(home.join(".bashrc")).unwrap();
    assert!(!bashrc.contains("Hermes Agent"), "{bashrc}");
    assert!(!bashrc.contains(".local/bin"), "{bashrc}");
    assert!(bashrc.contains("KEEP=1"), "{bashrc}");
    assert!(!home.join(".cache/hermes").exists());
    assert!(!home.join(".local/share/hermes").exists());
    // Named profiles survive a default full uninstall even though their config directory stays.
    assert!(state.join("profiles/coder/config.yaml").is_file());
}

#[test]
fn keep_data_uninstall_preserves_xdg_data_but_removes_cache_and_wrapper() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    std::fs::create_dir_all(home.join(".cache/hermes")).unwrap();
    std::fs::create_dir_all(home.join(".local/share/hermes")).unwrap();
    std::fs::write(
        home.join(".local/bin/hermes"),
        "#!/bin/sh\nexec python -m hermes_cli.main \"$@\"\n",
    )
    .unwrap();
    std::fs::write(home.join(".cache/hermes/state"), "cache").unwrap();
    std::fs::write(home.join(".local/share/hermes/data"), "data").unwrap();
    let keep = cli(&state, &["uninstall", "--yes"]);
    assert!(keep.status.success(), "{}", stderr(&keep));
    let text = stdout(&keep);
    assert!(text.contains("Uninstall Complete!"), "{text}");
    assert!(state.join("config.yaml").is_file());
    assert!(!home.join(".local/bin/hermes").exists());
    assert!(!home.join(".cache/hermes").exists());
    assert_eq!(
        std::fs::read_to_string(home.join(".local/share/hermes/data")).unwrap(),
        "data"
    );
}

#[test]
fn data_only_uninstall_leaves_global_cleanup_alone() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    std::fs::create_dir_all(home.join(".cache/hermes")).unwrap();
    std::fs::write(
        home.join(".local/bin/hermes"),
        "#!/bin/sh\nexec python -m hermes_cli.main \"$@\"\n",
    )
    .unwrap();
    std::fs::write(home.join(".cache/hermes/state"), "cache").unwrap();
    let data = cli(&state, &["uninstall", "--data", "--yes"]);
    assert!(data.status.success(), "{}", stderr(&data));
    assert!(home.join(".local/bin/hermes").is_file());
    assert!(home.join(".cache/hermes/state").is_file());
    assert!(state.join("profiles/coder/config.yaml").is_file());
}

#[test]
fn keep_data_uninstall_removes_code_checkout_and_legacy_runtime_trees_only() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let code = state.join("hermes-agent");
    std::fs::create_dir_all(code.join(".git")).unwrap();
    std::fs::create_dir_all(code.join("hermes_cli")).unwrap();
    std::fs::write(code.join("hermes_cli/__init__.py"), "").unwrap();
    std::fs::create_dir_all(state.join("node/bin")).unwrap();
    std::fs::write(state.join("node/bin/node"), "node").unwrap();
    std::fs::create_dir_all(state.join("bin")).unwrap();
    std::fs::write(state.join("bin/uv"), "uv").unwrap();
    std::fs::write(state.join("bin/my-script"), "#!/bin/sh\necho keep\n").unwrap();

    let dry = cli(&state, &["uninstall", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let text = stdout(&dry);
    assert!(mentions_path(&text, &code), "{text}");
    assert!(mentions_path(&text, &state.join("node")), "{text}");
    assert!(mentions_path(&text, &state.join("bin/uv")), "{text}");
    assert!(code.join("hermes_cli/__init__.py").is_file());
    assert!(state.join("node/bin/node").is_file());
    assert!(state.join("bin/uv").is_file());

    let keep = cli(&state, &["uninstall", "--yes"]);
    assert!(keep.status.success(), "{}", stderr(&keep));
    let text = stdout(&keep);
    assert!(text.contains("Uninstall Complete!"), "{text}");
    assert!(!code.exists());
    assert!(!state.join("node").exists());
    assert!(!state.join("bin/uv").exists());
    assert!(state.join("bin/my-script").is_file());
    assert!(state.join("config.yaml").is_file());
    assert!(state.join(".env").is_file());
    assert!(state.join("cron/jobs.json").is_file());
    assert!(state.join("profiles/coder/config.yaml").is_file());
}

#[test]
fn sealed_steward_refuses_code_removal_but_data_uninstall_is_allowed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let code = state.join("hermes-agent");
    std::fs::create_dir_all(&code).unwrap();
    std::fs::write(
        code.join("install-stamp.json"),
        "{\"distribution\":\"docker\",\"updateMechanism\":\"external\"}",
    )
    .unwrap();
    std::fs::write(code.join("frozen.txt"), "sealed").unwrap();

    for arguments in [
        vec!["uninstall", "--yes"],
        vec!["uninstall", "--full", "--yes"],
        vec!["uninstall", "--gui", "--yes"],
    ] {
        let refused = cli(&state, &arguments);
        assert!(!refused.status.success(), "{arguments:?} should refuse");
        let text = format!("{}{}", stdout(&refused), stderr(&refused));
        assert!(text.contains("Docker image"), "{text}");
        assert!(text.contains("hermes uninstall --data"), "{text}");
        assert!(code.join("frozen.txt").is_file());
        assert!(state.join("config.yaml").is_file());
    }

    let data = cli(&state, &["uninstall", "--data", "--yes"]);
    assert!(data.status.success(), "{}", stderr(&data));
    assert!(!state.join("config.yaml").exists());
    assert!(state.join(".hermes-data-removed").is_file());
    assert!(code.join("frozen.txt").is_file());

    // An unstamped gitless tree is sealed under "unknown".
    let temporary = TempDir::new().unwrap();
    let unknown = temporary.path().join("home");
    seed_home(&unknown);
    std::fs::create_dir_all(unknown.join("hermes-agent")).unwrap();
    std::fs::write(unknown.join("hermes-agent/keep.txt"), "x").unwrap();
    let refused = cli(&unknown, &["uninstall", "--full", "--yes"]);
    assert!(!refused.status.success());
    let text = format!("{}{}", stdout(&refused), stderr(&refused));
    assert!(text.contains("managed by unknown"), "{text}");
    assert!(unknown.join("hermes-agent/keep.txt").is_file());
}

#[test]
fn mode_compatibility_is_noninteractive_and_desktop_userdata_requires_data_mode() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    let userdata = temporary.path().join("desktop-variant");
    std::fs::create_dir_all(&userdata).unwrap();
    std::fs::write(userdata.join("preferences.json"), "{}").unwrap();

    let conflict = cli(&state, &["uninstall", "--mode", "full", "--data", "--yes"]);
    assert!(!conflict.status.success());
    assert!(state.join("config.yaml").is_file());

    let bad_mode = cli(&state, &["uninstall", "--mode", "bogus"]);
    assert!(!bad_mode.status.success());

    let bad_userdata = cli(
        &state,
        &[
            "uninstall",
            "--full",
            "--desktop-userdata",
            userdata.to_str().unwrap(),
            "--yes",
        ],
    );
    assert!(!bad_userdata.status.success());
    assert!(userdata.join("preferences.json").is_file());

    // --mode data is non-interactive (no stdin) and honors --desktop-userdata.
    let data = cli(
        &state,
        &[
            "uninstall",
            "--mode",
            "data",
            "--desktop-userdata",
            userdata.to_str().unwrap(),
        ],
    );
    assert!(data.status.success(), "{}", stderr(&data));
    assert!(!state.join("config.yaml").exists());
    assert!(!state.join(".env").exists());
    assert!(!userdata.exists());
    assert!(state.join("profiles/coder/config.yaml").is_file());

    // --mode full proceeds without a typed confirmation prompt (named profiles still require
    // the explicit --remove-profiles opt-in).
    let full = cli(
        &state,
        &["uninstall", "--mode", "full", "--remove-profiles"],
    );
    assert!(full.status.success(), "{}", stderr(&full));
    assert!(
        stdout(&full).contains("Uninstall Complete!"),
        "{}",
        stdout(&full)
    );
    assert!(!state.join("profiles/coder/config.yaml").exists());
    assert!(home.exists());
}

#[test]
fn gui_uninstall_and_summary_clean_artifacts_keep_agent_data_and_respect_keep_data() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    let code = state.join("hermes-agent");
    std::fs::create_dir_all(code.join(".git")).unwrap();
    std::fs::create_dir_all(code.join("hermes_cli")).unwrap();
    std::fs::write(code.join("hermes_cli/__init__.py"), "# agent\n").unwrap();
    std::fs::create_dir_all(code.join("node_modules/shared")).unwrap();
    std::fs::write(code.join("node_modules/shared/index.js"), "shared").unwrap();
    for path in [
        code.join("apps/desktop/dist/index.html"),
        code.join("apps/desktop/release/artifact"),
        code.join("apps/desktop/node_modules/private.js"),
        state.join("desktop-build-stamp.json"),
        state.join("desktop-installed-apps.json"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "gui").unwrap();
    }
    let userdata = if cfg!(target_os = "macos") {
        home.join("Library")
            .join("Application Support")
            .join("Hermes")
    } else if cfg!(target_os = "windows") {
        home.join("AppData").join("Roaming").join("Hermes")
    } else {
        home.join(".config").join("Hermes")
    };
    std::fs::create_dir_all(&userdata).unwrap();
    std::fs::write(userdata.join("connections.json"), "{}").unwrap();

    let summary = cli(&state, &["uninstall", "--gui-summary"]);
    assert!(summary.status.success(), "{}", stderr(&summary));
    let parsed: serde_json::Value = serde_json::from_str(stdout(&summary).trim()).unwrap();
    assert_eq!(parsed["gui_installed"], serde_json::json!(true));
    assert_eq!(parsed["userdata_exists"], serde_json::json!(true));
    assert_eq!(parsed["steward"], serde_json::json!("git"));
    assert_eq!(parsed["code_removal_allowed"], serde_json::json!(true));
    assert_eq!(
        parsed["userdata_dir"],
        serde_json::json!(userdata.display().to_string())
    );
    assert!(
        parsed["source_built_artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value
                .as_str()
                .unwrap()
                .replace('\\', "/")
                .contains("apps/desktop/dist")),
        "{parsed}"
    );

    let dry = cli(&state, &["uninstall", "--gui", "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    let text = stdout(&dry);
    assert!(
        text.contains("Dry run: no files or processes changed."),
        "{text}"
    );
    assert!(!text.contains("Chat GUI Uninstalled!"), "{text}");
    assert!(code.join("apps/desktop/dist/index.html").is_file());
    assert!(userdata.join("connections.json").is_file());

    let gui = cli(&state, &["uninstall", "--mode", "gui"]);
    assert!(gui.status.success(), "{}", stderr(&gui));
    assert!(
        stdout(&gui).contains("Chat GUI Uninstalled!"),
        "{}",
        stdout(&gui)
    );
    assert!(!code.join("apps/desktop/dist").exists());
    assert!(!code.join("apps/desktop/release").exists());
    assert!(!code.join("apps/desktop/node_modules").exists());
    assert!(!state.join("desktop-build-stamp.json").exists());
    assert!(!state.join("desktop-installed-apps.json").exists());
    assert!(!userdata.exists());
    assert!(code.join("hermes_cli/__init__.py").is_file());
    assert!(code.join("node_modules/shared/index.js").is_file());
    assert!(state.join("config.yaml").is_file());
    assert!(state.join(".env").is_file());

    // Keep-data uninstall removes GUI artifacts/record but preserves desktop userData.
    std::fs::create_dir_all(code.join("apps/desktop/dist")).unwrap();
    std::fs::write(code.join("apps/desktop/dist/index.html"), "gui").unwrap();
    std::fs::write(state.join("desktop-installed-apps.json"), "{}").unwrap();
    std::fs::create_dir_all(&userdata).unwrap();
    std::fs::write(userdata.join("connections.json"), "{}").unwrap();
    let keep = cli(&state, &["uninstall", "--yes"]);
    assert!(keep.status.success(), "{}", stderr(&keep));
    assert!(!code.join("apps/desktop/dist").exists());
    assert!(!state.join("desktop-installed-apps.json").exists());
    assert!(userdata.join("connections.json").is_file());
    assert!(state.join("config.yaml").is_file());

    // Full uninstall removes userData too.
    let full = cli(&state, &["uninstall", "--full", "--yes"]);
    assert!(full.status.success(), "{}", stderr(&full));
    assert!(!userdata.exists());
}

#[test]
fn dashboard_launchd_jobs_are_swept_with_fake_runner() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    let launch_agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&launch_agents).unwrap();
    std::fs::write(
        launch_agents.join("com.user.hermes-dashboard.plist"),
        "<plist><dict><key>Label</key><string>com.user.hermes-dashboard</string>\
         <key>ProgramArguments</key><array><string>/usr/local/bin/hermes</string>\
         <string>dashboard</string></array></dict></plist>",
    )
    .unwrap();
    std::fs::write(
        launch_agents.join("com.user.keep.plist"),
        "<plist><dict><key>Label</key><string>com.user.keep</string>\
         <key>ProgramArguments</key><array><string>/usr/bin/say</string>\
         <string>hi</string></array></dict></plist>",
    )
    .unwrap();
    let runner_log = temporary.path().join("runner.log");
    let log_env = runner_log.to_string_lossy().into_owned();
    let full = cli_home_env(
        &state,
        &["uninstall", "--full", "--yes"],
        &[("HERMES_FAKE_SERVICE_RUNNER", &log_env)],
    );
    assert!(full.status.success(), "{}", stderr(&full));
    assert!(
        !launch_agents
            .join("com.user.hermes-dashboard.plist")
            .exists()
    );
    assert!(launch_agents.join("com.user.keep.plist").exists());
    let calls = std::fs::read_to_string(&runner_log).unwrap();
    assert!(calls.contains("com.user.hermes-dashboard"), "{calls}");
    assert!(calls.contains("launchctl bootout gui/"), "{calls}");
}

#[test]
fn full_uninstall_with_profiles_removes_profile_alias_wrappers() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_home(&state);
    let home = user_home(&state);
    std::fs::create_dir_all(home.join(".local/bin")).unwrap();
    for name in ["coder", "other"] {
        std::fs::write(
            home.join(".local/bin").join(name),
            format!("#!/bin/sh\nexec hermes -p {name} \"$@\"\n"),
        )
        .unwrap();
    }
    let removed = cli(
        &state,
        &["uninstall", "--full", "--remove-profiles", "--yes"],
    );
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!home.join(".local/bin/coder").exists());
    assert!(!home.join(".local/bin/other").exists());
    assert!(!state.join("profiles").exists());
}
