use std::path::{Path, PathBuf};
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

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn shows_the_current_model_and_registered_providers() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "model:\n  default: safe-model\n  provider: openrouter\n",
    );
    let output = cli(&state, &["model"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("Current model:    safe-model"), "{text}");
    assert!(text.contains("Current provider: openrouter"), "{text}");
    assert!(text.contains("Registered providers:"), "{text}");
    assert!(text.contains("deepseek"), "{text}");
    assert!(text.contains("router"), "{text}");
    assert!(text.contains("lmstudio"), "{text}");
    assert!(!text.contains("not ported"), "{text}");
}

#[test]
fn defaults_and_refresh_are_reported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(&state, &["model", "--refresh"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Current model:    (not set)"), "{text}");
    assert!(text.contains("Current provider: (auto)"), "{text}");
    assert!(text.contains("Live model-catalog refresh"), "{text}");
}

#[test]
fn model_output_displays_cached_catalog_pricing_and_capabilities() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: gpt-6.2-sol\n  provider: openai-api\n",
    );
    std::fs::write(
        profile.join("models_dev_cache.json"),
        serde_json::json!({
            "openai": {
                "id": "openai",
                "name": "OpenAI",
                "models": {
                    "gpt-6.2-sol": {
                        "id": "gpt-6.2-sol",
                        "reasoning": true,
                        "tool_call": true,
                        "attachment": true,
                        "modalities": {"input": ["text", "image"], "output": ["text"]},
                        "limit": {"context": 1000000, "output": 64000},
                        "cost": {"input": 2.0, "output": 10.0, "cache_read": 0.2}
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let output = cli(&state, &["model", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    let row = payload["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "openai-api")
        .unwrap();
    assert_eq!(row["provider_metadata"]["name"], "OpenAI");
    assert_eq!(
        row["model_metadata"]["gpt-6.2-sol"]["context_window"],
        1_000_000
    );
    assert_eq!(row["pricing"]["gpt-6.2-sol"]["input"], "$2.00");
    assert_eq!(row["pricing"]["gpt-6.2-sol"]["output"], "$10.00");
    assert_eq!(row["capabilities"]["gpt-6.2-sol"]["reasoning"], true);

    let human = cli(&state, &["model"]);
    let text = stdout(&human);
    assert!(text.contains("Context window:   1000000 tokens"), "{text}");
    assert!(text.contains("Capabilities:"), "{text}");
    assert!(
        text.contains("Pricing:          $2.00 input / $10.00 output per Mtok"),
        "{text}"
    );
}
