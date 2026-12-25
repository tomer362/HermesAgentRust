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

fn cli(state: &Path, arguments: &[&str]) -> Output {
    let home = user_home(state);
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap()
}

fn cli_profile(state: &Path, profile: &str, arguments: &[&str]) -> Output {
    let home = user_home(state);
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap()
}

fn cli_default(state: &Path, arguments: &[&str]) -> Output {
    cli_profile(state, "default", arguments)
}

fn cli_home_env(state: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let home = user_home(state);
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn cli_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let home = user_home(state);
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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
