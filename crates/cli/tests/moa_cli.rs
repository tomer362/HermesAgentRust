#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_config::document::{get_path, parse_document};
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

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

fn config(profile: &Path) -> serde_json::Value {
    parse_document(&std::fs::read_to_string(profile.join("config.yaml")).unwrap()).unwrap()
}

#[test]
fn lists_presets_with_default_active_and_mismatch_note() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "model:\n  provider: openrouter\nmoa:\n  default_preset: review\n  active_preset: review\n  presets:\n    review:\n      reference_models:\n        - provider: openrouter\n          model: deepseek\n        - provider: anthropic\n          model: claude\n          reasoning_effort: high\n      aggregator:\n        provider: anthropic\n        model: opus\n    second:\n      reference_models:\n        - provider: openai\n          model: gpt\n      aggregator:\n        provider: openai\n        model: gpt-5\n",
    );

    let listed = stdout(&cli(&state, &["moa", "list"]));
    assert!(listed.contains("Mixture of Agents presets"), "{listed}");
    assert!(listed.contains("Default: review"), "{listed}");
    assert!(listed.contains("Active in config: review"), "{listed}");
    assert!(listed.contains("* review"), "{listed}");
    assert!(listed.contains("1. openrouter:deepseek"), "{listed}");
    assert!(
        listed.contains("2. anthropic:claude [reasoning=high]"),
        "{listed}"
    );
    assert!(listed.contains("Aggregator: anthropic:opus"), "{listed}");
    assert!(
        listed.contains("Aggregator is on anthropic; the whole tool loop will be billed there, not to openrouter."),
        "{listed}"
    );
    assert!(listed.contains("second"), "{listed}");

    let alias = stdout(&cli(&state, &["moa", "ls"]));
    assert_eq!(alias, listed);

    let configure = cli(&state, &["moa", "configure"]);
    assert_eq!(configure.status.code(), Some(1));
    assert!(stdout(&configure).contains("interactive MoA configure is not ported"));
}

#[test]
fn deletes_presets_and_updates_default_and_active() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "moa:\n  default_preset: review\n  active_preset: review\n  presets:\n    review:\n      reference_models:\n        - provider: openrouter\n          model: deepseek\n      aggregator:\n        provider: anthropic\n        model: opus\n    second:\n      reference_models:\n        - provider: openai\n          model: gpt\n      aggregator:\n        provider: openai\n        model: gpt-5\n",
    );

    let deleted = cli(&state, &["moa", "delete", "review"]);
    assert!(deleted.status.success(), "{}", stderr(&deleted));
    assert!(stdout(&deleted).contains("Deleted MoA preset: review"));
    let stored = config(&profile);
    let presets = get_path(&stored, "moa.presets").unwrap().unwrap();
    assert!(presets.get("review").is_none(), "{presets}");
    assert!(presets.get("second").is_some(), "{presets}");
    assert_eq!(stored["moa"]["default_preset"], "second");
    assert_eq!(stored["moa"]["active_preset"], "");

    let only = cli(&state, &["moa", "rm", "second"]);
    assert_eq!(only.status.code(), Some(1));
    assert!(
        stderr(&only).contains("Cannot delete the only MoA preset"),
        "{}",
        stderr(&only)
    );

    let missing = cli(&state, &["moa", "delete", "nope"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("Unknown MoA preset: nope"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn defaults_and_legacy_flat_configs_are_listed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "model:\n  default: test\n");
    let defaults = stdout(&cli(&state, &["moa"]));
    assert!(defaults.contains("Default: default"), "{defaults}");
    assert!(defaults.contains("Active in config: (off)"), "{defaults}");
    assert!(defaults.contains("* default"), "{defaults}");
    assert!(defaults.contains("openai-codex:"), "{defaults}");
    assert!(defaults.contains("openrouter:"), "{defaults}");

    let legacy_state = temporary.path().join("legacy");
    seed(
        &legacy_state,
        "moa:\n  reference_models:\n    - provider: custom\n      model: one\n  aggregator:\n    provider: custom\n    model: two\n",
    );
    let legacy = stdout(&cli(&legacy_state, &["moa", "list"]));
    assert!(legacy.contains("* default"), "{legacy}");
    assert!(legacy.contains("1. custom:one"), "{legacy}");
    assert!(legacy.contains("Aggregator: custom:two"), "{legacy}");
}

#[test]
fn delete_preserves_other_preset_settings() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "moa:\n  default_preset: keep\n  presets:\n    keep:\n      enabled: true\n      timeout: 45\n      reference_models:\n        - provider: openrouter\n          model: one\n      aggregator:\n        provider: openrouter\n        model: two\n    drop:\n      enabled: true\n      timeout: 10\n      reference_models:\n        - provider: openrouter\n          model: three\n      aggregator:\n        provider: openrouter\n        model: four\n",
    );
    let deleted = cli(&state, &["moa", "delete", "drop"]);
    assert!(deleted.status.success(), "{}", stderr(&deleted));
    let config = config(&profile);
    assert!(config["moa"]["presets"].get("drop").is_none());
    assert_eq!(config["moa"]["presets"]["keep"]["timeout"], 45);
    assert_eq!(
        config["moa"]["presets"]["keep"]["reference_models"][0]["model"],
        "one"
    );
}

#[test]
fn presets_keep_config_order_and_delete_keeps_the_rest_in_place() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "moa:\n  default_preset: zeta\n  presets:\n    zeta:\n      reference_models:\n        - provider: a\n          model: one\n      aggregator:\n        provider: a\n        model: two\n    alpha:\n      reference_models:\n        - provider: a\n          model: three\n      aggregator:\n        provider: a\n        model: four\n    mid:\n      reference_models:\n        - provider: a\n          model: five\n      aggregator:\n        provider: a\n        model: six\n",
    );
    let listed = stdout(&cli(&state, &["moa", "list"]));
    let zeta = listed.find("* zeta").unwrap();
    let alpha = listed.find("  alpha").unwrap();
    let mid = listed.find("  mid").unwrap();
    assert!(zeta < alpha && alpha < mid, "{listed}");

    let deleted = cli(&state, &["moa", "delete", "zeta"]);
    assert!(deleted.status.success(), "{}", stderr(&deleted));
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(
        text.find("alpha:").unwrap() < text.find("mid:").unwrap(),
        "{text}"
    );
    assert_eq!(config(&profile)["moa"]["default_preset"], "alpha");
}
