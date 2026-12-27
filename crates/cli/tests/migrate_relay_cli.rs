#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn seed_profile(state: &Path, name: &str, env: &str) -> std::path::PathBuf {
    let profile = if name == "default" {
        state.to_path_buf()
    } else {
        state.join("profiles").join(name)
    };
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: m\n").unwrap();
    std::fs::write(profile.join(".env"), env).unwrap();
    profile
}

#[test]
fn migrate_relay_converts_legacy_vars_and_selects_the_toml() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let profile = seed_profile(
        &state,
        "coder",
        "OPENAI_API_KEY=sk-test\nHERMES_NEMO_RELAY_ATOF_ENABLED=1\nHERMES_NEMO_RELAY_ATOF_OUTPUT_DIRECTORY=/tmp/atof\nHERMES_NEMO_RELAY_ATIF_ENABLED=1\nHERMES_NEMO_RELAY_ATIF_FILENAME_TEMPLATE=trajectory-{session_id}.json\n",
    );
    let profile = std::fs::canonicalize(&profile).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["migrate", "relay"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out = stdout(&output);
    assert!(
        out.contains("NeMo Relay exporter configuration migrated"),
        "{out}"
    );
    let toml = std::fs::read_to_string(profile.join("relay-plugins.toml")).unwrap();
    assert!(toml.contains("version = 1"), "{toml}");
    assert!(toml.contains("kind = \"observability\""), "{toml}");
    assert!(toml.contains("type = \"file\""), "{toml}");
    assert!(toml.contains("output_directory = \"/tmp/atof\""), "{toml}");
    assert!(
        toml.contains("filename_template = \"trajectory-{session_id}.json\""),
        "{toml}"
    );
    assert!(
        toml.contains("[components.config.opentelemetry]\nenabled = false"),
        "{toml}"
    );
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(env.contains("OPENAI_API_KEY=sk-test"), "{env}");
    assert!(
        env.contains("# migrated to relay-plugins.toml: HERMES_NEMO_RELAY_ATOF_ENABLED=1"),
        "{env}"
    );
    let expected_path = profile.join("relay-plugins.toml").display().to_string();
    let unquoted = format!("HERMES_NEMO_RELAY_PLUGINS_TOML={expected_path}");
    let quoted = format!(
        "HERMES_NEMO_RELAY_PLUGINS_TOML=\"{}\"",
        expected_path.replace('\\', "\\\\").replace('"', "\\\"")
    );
    assert!(env.contains(&unquoted) || env.contains(&quoted), "{env}");
    let again = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["migrate", "relay"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        stdout(&again).contains("nothing to migrate (no legacy exporter variables)"),
        "{}",
        stdout(&again)
    );
}

#[test]
fn migrate_relay_all_profiles_migrates_each_home_separately() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let work = seed_profile(
        &state,
        "work",
        "HERMES_NEMO_RELAY_ATIF_ENABLED=1\nHERMES_NEMO_RELAY_ATIF_OUTPUT_DIRECTORY=/tmp/atif\n",
    );
    let idle = seed_profile(&state, "idle", "SLACK_BOT_TOKEN=y\n");
    seed_profile(&state, "default", "OPENAI_API_KEY=x\n");
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args(["migrate", "relay", "--all-profiles"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(work.join("relay-plugins.toml").is_file());
    assert!(!idle.join("relay-plugins.toml").exists());
    assert!(!state.join("relay-plugins.toml").exists());
    assert_eq!(
        std::fs::read_to_string(idle.join(".env")).unwrap(),
        "SLACK_BOT_TOKEN=y\n"
    );
    let env = std::fs::read_to_string(work.join(".env")).unwrap();
    let expected_path = work.join("relay-plugins.toml").display().to_string();
    let unquoted = format!("HERMES_NEMO_RELAY_PLUGINS_TOML={expected_path}");
    let quoted = format!(
        "HERMES_NEMO_RELAY_PLUGINS_TOML=\"{}\"",
        expected_path.replace('\\', "\\\\").replace('"', "\\\"")
    );
    assert!(env.contains(&unquoted) || env.contains(&quoted), "{env}");
}
