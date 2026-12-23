#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n  provider: openrouter\nterminal:\n  backend: docker\nagent:\n  max_turns: 7\n",
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\nDEEPSEEK_API_KEY=short\n",
    )
    .unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    std::fs::write(
        profile.join("cron/jobs.json"),
        r#"{"jobs":[{"enabled":true},{"enabled":false}]}"#,
    )
    .unwrap();
    profile
}

#[test]
fn dump_reports_the_supported_setup_fields_without_secrets() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["dump"]);
    assert!(output.status.success());
    let text = stdout(&output);
    for expected in [
        "--- hermes dump ---",
        "profile:          coder",
        "model:            safe-model",
        "provider:         openrouter",
        "terminal:         docker",
        "openrouter           set",
        "deepseek             set",
        "config_overrides:",
        "agent.max_turns: 7",
        "cron_jobs:          1 active / 2 total",
        "skills:             1",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
    let version = text
        .lines()
        .find(|line| line.starts_with("version:"))
        .unwrap_or_default();
    assert!(version.contains("Hermes Agent v"), "{version}");
    assert!(version.contains('['), "{version}");
    assert!(version.contains("] ("), "{version}");
    assert!(!text.contains("sk-or-v1-abcdefghijklmnop"), "{text}");
    assert!(!text.contains("short"), "{text}");
}

#[test]
fn show_keys_masks_credentials() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["dump", "--show-keys"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("sk-o...mnop"), "{text}");
    assert!(text.contains("***"), "{text}");
    let version = text
        .lines()
        .find(|line| line.starts_with("version:"))
        .unwrap_or_default();
    assert!(version.contains("Hermes Agent v"), "{version}");
    assert!(version.contains('['), "{version}");
    assert!(version.contains("] ("), "{version}");
    assert!(!text.contains("sk-or-v1-abcdefghijklmnop"), "{text}");
}

#[test]
fn shell_only_keys_are_flagged_but_dotenv_keys_are_not() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .arg("dump")
        .env("OPENAI_API_KEY", "sk-shell-only-secret")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("openai               set (shell only — not in .env; managed/desktop backend may not see it)"),
        "{text}"
    );
    assert!(
        text.contains("openrouter           set\n") || text.contains("openrouter           set "),
        "{text}"
    );
    assert!(
        !text.contains("shell only")
            || text
                .lines()
                .filter(|line| line.contains("shell only"))
                .count()
                == 1,
        "{text}"
    );
    assert!(!text.contains("sk-shell-only-secret"), "{text}");
    assert!(
        !text.contains("openrouter           set (shell only"),
        "{text}"
    );

    let masked = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["dump", "--show-keys"])
        .env("OPENAI_API_KEY", "sk-shell-only-secret")
        .output()
        .unwrap();
    let text = stdout(&masked);
    assert!(text.contains("shell only"), "{text}");
    assert!(!text.contains("sk-shell-only-secret"), "{text}");
}

#[test]
fn dump_reports_config_enabled_platforms() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("platforms:\n  matrix:\n    enabled: true\n  discord:\n    enabled: false\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();

    let text = stdout(&cli(&state, &["dump"]));
    assert!(text.contains("platforms:          matrix"), "{text}");
    assert!(!text.contains("discord"), "{text}");
}

#[test]
fn dump_reports_enabled_plugins() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    config.push_str("plugins:\n  enabled:\n    - local\n    - demo\n");
    std::fs::write(profile.join("config.yaml"), config).unwrap();

    let text = stdout(&cli(&state, &["dump"]));
    assert!(text.contains("plugins:            demo, local"), "{text}");
}

#[test]
fn dump_discovers_installed_plugin_manifests() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("plugins/demo")).unwrap();
    std::fs::write(
        profile.join("plugins/demo/plugin.yaml"),
        "name: demo-plugin\ndescription: Demo\n",
    )
    .unwrap();

    let text = stdout(&cli(&state, &["dump"]));
    assert!(text.contains("plugins:            demo-plugin"), "{text}");
}

#[test]
fn dump_detects_credential_pool_entries_for_provider_aliases() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("auth.json"),
        r#"{
            "credential_pool": {
                "zai": [{"access_token": "pool-zai-secret"}],
                "kimi-coding": [{"access_token": "pool-kimi-secret"}],
                "openai-api": [{"access_token": "pool-openai-secret"}],
                "anthropic": [{"agent_key": "pool-anthropic-secret"}],
                "nous": [{"access_token": "   "}]
            }
        }"#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .arg("dump")
        .env_remove("ZAI_API_KEY")
        .env_remove("KIMI_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_TOKEN")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("NOUS_API_KEY")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    for expected in [
        "zai                  set (auth pool)",
        "kimi                 set (auth pool)",
        "openai               set (auth pool)",
        "anthropic            set (auth pool)",
        "anthropic_token      set (auth pool)",
        "nous                 not set",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
    assert!(!text.contains("pool-zai-secret"), "{text}");
}

#[test]
fn empty_or_quoted_empty_dotenv_keys_do_not_hide_shell_only_warnings() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join(".env"),
        "\u{feff}# comment=1\nexport OPENROUTER_API_KEY=sk-or-v1-abcdefghijklmnop\nEMPTY_KEY=\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .arg("dump")
        .env("TAVILY_API_KEY", "tvly-shell-secret")
        .env("FAL_KEY", "")
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("tavily               set (shell only — not in .env; managed/desktop backend may not see it)"),
        "{text}"
    );
    assert!(text.contains("fal                  not set"), "{text}");
    assert!(
        !text.contains("openrouter           set (shell only"),
        "{text}"
    );
}

#[test]
fn dump_reports_dynamic_git_provenance_from_a_temp_repo() {
    let temp = TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(repo.join("file.txt"), "x").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "add",
            ".",
        ][..],
        &[
            "-c",
            "user.email=t@example.com",
            "-c",
            "user.name=t",
            "commit",
            "-m",
            "scratch",
            "--no-gpg-sign",
        ][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(status.success());
    }
    let expected = {
        let output = Command::new("git")
            .args(["rev-parse", "--short=8", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let expected_date = {
        let output = Command::new("git")
            .args(["log", "-1", "--format=%cd", "--date=short", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("dump")
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    let version = text
        .lines()
        .find(|line| line.starts_with("version:"))
        .unwrap_or_default();
    assert!(
        version.contains(&format!("[{expected}] ({expected_date})")),
        "{version}"
    );
}

#[test]
fn dump_reports_plugin_versions_sources_and_nested_discovery() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("plugins/web/exa")).unwrap();
    std::fs::write(
        profile.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins/portable")).unwrap();
    std::fs::write(
        profile.join("plugins/portable/plugin.json"),
        r#"{"name":"portable","version":"0.1"}"#,
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins/cloned/.git")).unwrap();
    std::fs::write(
        profile.join("plugins/cloned/plugin.yaml"),
        "name: cloned\nversion: 3.0.0\n",
    )
    .unwrap();
    let text = stdout(&cli(&state, &["dump"]));
    for expected in [
        "exa v2.0.0 (user)",
        "portable v0.1 (user)",
        "cloned v3.0.0 (git)",
    ] {
        assert!(text.contains(expected), "missing {expected:?}: {text}");
    }
}

#[test]
fn dump_reports_live_pid_gateway_and_stopped_manual_gateway() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let pid = std::process::id();
    std::fs::write(
        profile.join("gateway.pid"),
        format!(r#"{{"pid":{pid},"kind":"hermes-gateway"}}"#),
    )
    .unwrap();
    let text = stdout(&cli(&state, &["dump"]));
    assert!(
        text.contains(&format!(
            "gateway:            running (manual process, pid {pid})"
        )),
        "{text}"
    );
    std::fs::remove_file(profile.join("gateway.pid")).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = listener.local_addr().unwrap().port();
    drop(listener);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .arg("dump")
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", closed.to_string())
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "gateway:            not running at 127.0.0.1:{closed} (stopped (manual process))"
        )),
        "{text}"
    );
}

#[test]
fn dump_reports_irc_google_chat_and_ntfy_env_platforms() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut env = std::fs::read_to_string(profile.join(".env")).unwrap();
    env.push_str(
        "IRC_SERVER=irc.example\nNTFY_TOPIC=alerts\nGOOGLE_CHAT_SERVICE_ACCOUNT_JSON=sa.json\n",
    );
    std::fs::write(profile.join(".env"), env).unwrap();
    let text = stdout(&cli(&state, &["dump"]));
    assert!(
        text.contains("platforms:          irc, google_chat, ntfy"),
        "{text}"
    );
}
