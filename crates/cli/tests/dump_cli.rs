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
