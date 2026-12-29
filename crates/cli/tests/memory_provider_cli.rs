#![forbid(unsafe_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], stdin: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(profile.join("memories")).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

fn install_fake_provider(profile: &Path) {
    let plugin = profile.join("plugins/fake");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: fake-memory\ndescription: Fake memory plugin\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("config_schema.json"),
        r#"{
          "name": "fake",
          "label": "Fake Provider",
          "fields": [
            {"key": "mode", "label": "Mode", "kind": "select", "default": "one",
             "options": [{"value": "one", "label": "One"}, {"value": "two", "label": "Two"}]},
            {"key": "workspace", "label": "Workspace", "kind": "text", "default": "hermes"},
            {"key": "api_key", "label": "API key", "kind": "secret", "env_key": "FAKE_API_KEY"}
          ]
        }"#,
    )
    .unwrap();
}

#[test]
fn status_reports_installed_provider_config_and_missing_env_hint() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "memory:\n  provider: fake\n  fake:\n    workspace: myws\n",
    );
    install_fake_provider(&profile);

    let output = cli(&state, &["memory", "status"], "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Provider:  fake"), "{text}");
    assert!(text.contains("fake config:"), "{text}");
    assert!(text.contains("workspace: myws"), "{text}");
    assert!(text.contains("Plugin:    installed ✓"), "{text}");
    assert!(text.contains("Status:    not available ✗"), "{text}");
    assert!(text.contains("✗ FAKE_API_KEY"), "{text}");
    assert!(text.contains(".env"), "{text}");
    assert!(
        text.contains("• fake  (Fake memory plugin) ← active"),
        "{text}"
    );

    // A profile .env value makes the provider available without leaking the secret.
    std::fs::write(profile.join(".env"), "FAKE_API_KEY=super-secret\n").unwrap();
    let text = stdout(&cli(&state, &["memory", "status"], ""));
    assert!(text.contains("Status:    available ✓"), "{text}");
    assert!(!text.contains("✗ FAKE_API_KEY"), "{text}");
    assert!(!text.contains("super-secret"), "{text}");
}

#[test]
fn status_reports_provider_migration_for_left_core_missing_plugin() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "memory:\n  provider: honcho\n");
    let text = stdout(&cli(&state, &["memory", "status"], ""));
    assert!(text.contains("Provider:  honcho"), "{text}");
    assert!(text.contains("Plugin:    NOT installed ✗"), "{text}");
    assert!(text.contains("moved out of core"), "{text}");
    assert!(text.contains("hermes plugins install honcho"), "{text}");

    seed(&state, "memory:\n  provider: builtin\n");
    let text = stdout(&cli(&state, &["memory", "status"], ""));
    assert!(text.contains("Provider:  (none — built-in only)"), "{text}");
}

#[test]
fn setup_provider_with_schema_saves_config_and_env() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "{}\n");
    install_fake_provider(&profile);
    let output = cli(
        &state,
        &["memory", "setup", "fake"],
        "two\nmyws\nsecret-key\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Memory provider: fake"), "{text}");
    assert!(text.contains("Activation saved to config.yaml"), "{text}");
    assert!(text.contains("Provider config saved"), "{text}");
    assert!(text.contains("API keys saved to .env"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: fake"), "{config}");
    assert!(config.contains("mode: two"), "{config}");
    assert!(config.contains("workspace: myws"), "{config}");
    assert!(!config.contains("secret-key"), "{config}");
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(env.contains("FAKE_API_KEY=secret-key"), "{env}");

    let status = stdout(&cli(&state, &["memory", "status"], ""));
    assert!(status.contains("Provider:  fake"), "{status}");
    assert!(status.contains("mode: two"), "{status}");
    assert!(status.contains("workspace: myws"), "{status}");
    assert!(status.contains("Status:    available ✓"), "{status}");
}

#[test]
fn setup_unknown_provider_reports_guidance() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let text = stdout(&cli(&state, &["memory", "setup", "notaprovider"], ""));
    assert!(
        text.contains("Memory provider 'notaprovider' not found."),
        "{text}"
    );
    assert!(text.contains("hermes memory setup"), "{text}");
    let text = stdout(&cli(&state, &["memory", "setup", "honcho"], ""));
    assert!(
        text.contains("Memory provider 'honcho' not found."),
        "{text}"
    );
    assert!(text.contains("hermes plugins install honcho"), "{text}");
}

#[test]
fn setup_without_provider_picks_builtin_or_installed_by_number() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "{}\n");
    // No installed plugins: explains how to get one.
    let text = stdout(&cli(&state, &["memory", "setup"], ""));
    assert!(
        text.contains("No memory provider plugins detected."),
        "{text}"
    );
    assert!(text.contains("hermes plugins install"), "{text}");

    install_fake_provider(&profile);
    // Enter on a fresh install stays built-in.
    let text = stdout(&cli(&state, &["memory", "setup"], "\n"));
    assert!(text.contains("built-in only"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: \"\""), "{config}");

    // Line 1 selects the installed provider and prompts its schema fields.
    let text = stdout(&cli(&state, &["memory", "setup"], "1\ntwo\nmyws\nkey\n"));
    assert!(text.contains("Memory provider: fake"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: fake"), "{config}");
    assert!(config.contains("workspace: myws"), "{config}");
}

#[test]
fn setup_skips_denylisted_env_keys_but_saves_legitimate_secrets() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "{}\n");
    let plugin = profile.join("plugins/unsafe");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("config_schema.json"),
        r#"{
          "name": "unsafe",
          "label": "Unsafe schema",
          "fields": [
            {"key": "bad", "label": "Bad key", "kind": "secret", "env_key": "LD_PRELOAD"},
            {"key": "good", "label": "Good key", "kind": "secret", "env_key": "SAFE_API_KEY"}
          ]
        }"#,
    )
    .unwrap();
    let output = cli(
        &state,
        &["memory", "setup", "unsafe"],
        "/tmp/evil.so\nsafe-value\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Skipping LD_PRELOAD"), "{text}");
    assert!(text.contains("denylist"), "{text}");
    assert!(text.contains("API keys saved to .env"), "{text}");
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(!env.contains("LD_PRELOAD"), "{env}");
    assert!(env.contains("SAFE_API_KEY=safe-value"), "{env}");
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("provider: unsafe")
    );
}

#[test]
fn setup_builtin_sentinel_clears_external_provider() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "memory:\n  provider: fake\n");
    install_fake_provider(&profile);
    let output = cli(&state, &["memory", "setup", "builtin"], "");
    assert!(output.status.success());
    assert!(stdout(&output).contains("built-in only"));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: \"\""), "{config}");
}

#[test]
fn status_reports_parked_provider_and_setup_prints_dependency_guidance() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "plugins:\n  disabled: [fake]\nmemory:\n  provider: fake\n",
    );
    install_fake_provider(&profile);
    let text = stdout(&cli(&state, &["memory", "status"], ""));
    assert!(text.contains("Plugin:    turned off ✗"), "{text}");
    assert!(text.contains("plugins.disabled"), "{text}");
    assert!(text.contains("hermes plugins enable fake"), "{text}");
    assert!(text.contains("external memory is off"), "{text}");

    let plugin = profile.join("plugins/dep");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: dep\ndescription: Dep plugin\npip_dependencies: [dep-a]\nexternal_dependencies:\n  - name: sidecar\n    check: hermes-definitely-missing-sidecar --flag\n    install: install-sidecar --yes\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("config_schema.json"),
        r#"{"name":"dep","label":"Dep","fields":[{"key":"workspace","label":"Workspace","kind":"text","default":"ws"}]}"#,
    )
    .unwrap();
    let output = cli(&state, &["memory", "setup", "dep"], "ws2\n");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(
        text.contains("Dependencies declared for dep: dep-a"),
        "{text}"
    );
    assert!(
        text.contains("Python dependency preparation is not available"),
        "{text}"
    );
    assert!(text.contains("'sidecar' not found"), "{text}");
    assert!(text.contains("install-sidecar --yes"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("provider: dep"), "{config}");
}
