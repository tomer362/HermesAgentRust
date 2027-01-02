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

#[tokio::test]
async fn refresh_json_merges_live_catalog_pricing_over_models_dev() {
    use axum::Router;
    use axum::routing::get;
    use serde_json::json;

    async fn models() -> axum::Json<serde_json::Value> {
        axum::Json(json!({
            "data": [
                {"id": "paid-model", "pricing": {"prompt": "0.000001", "completion": "0.000003",
                    "input_cache_read": "0.0000001"}},
                {"id": "kilo-auto/free", "isFree": true,
                    "pricing": {"prompt": "0.000002", "completion": "0.000004"}},
                {"id": "varies", "pricing": {"prompt": "-1", "completion": "-1"}}
            ]
        }))
    }
    let app = Router::new().fallback(get(models));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: paid-model\n  provider: kilocode\n",
    );
    std::fs::write(
        profile.join("models_dev_cache.json"),
        json!({"kilo": {"id": "kilo", "name": "Kilo", "models": {
            "paid-model": {"id": "paid-model", "tool_call": true,
                "cost": {"input": 9.0, "output": 9.0}}
        }}})
        .to_string(),
    )
    .unwrap();
    let _ = std::fs::remove_file(profile.join("sessions.sqlite3"));
    let state_for_command = state.clone();
    let output = tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_hermes"))
            .arg("--state-dir")
            .arg(&state_for_command)
            .arg("--profile")
            .arg("coder")
            .args(["model", "--json", "--refresh"])
            .env("KILOCODE_API_KEY", "kilo-live-key")
            .env("KILOCODE_BASE_URL", format!("http://{address}/api/gateway"))
            .output()
            .unwrap()
    })
    .await
    .unwrap();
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
        .find(|row| row["slug"] == "kilocode")
        .unwrap();
    assert!(
        row["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "paid-model")
    );
    // Live catalog pricing wins over the stale models.dev cache row.
    assert_eq!(row["pricing"]["paid-model"]["input"], "$1.00");
    assert_eq!(row["pricing"]["paid-model"]["output"], "$3.00");
    assert_eq!(row["pricing"]["paid-model"]["cache"], "$0.10");
    assert_eq!(row["pricing"]["kilo-auto/free"]["input"], "free");
    assert_eq!(row["pricing"]["kilo-auto/free"]["output"], "free");
    assert!(row["pricing"].get("varies").is_none());
}

#[test]
fn non_refresh_model_json_reads_disk_pricing_mirror_and_policy_allowlist() {
    use hermes_providers::pricing::{PricingEntry, UsageBasis};

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: curated-only\n  provider: deepseek\n",
    );
    let base = "https://nous-cli-mirror.example/v1";
    // Unpadded base64url of `{"policy_present":true}`.
    let token = "h.eyJwb2xpY3lfcHJlc2VudCI6dHJ1ZX0.s";
    let key = token;
    std::fs::write(
        profile.join(".env"),
        format!("NOUS_API_KEY={key}\nNOUS_INFERENCE_BASE_URL={base}\n"),
    )
    .unwrap();
    std::fs::write(
        profile.join("auth.json"),
        serde_json::json!({
            "version": 1,
            "providers": {"nous": {"access_token": token}}
        })
        .to_string(),
    )
    .unwrap();
    let scope = hermes_providers::live_pricing::pricing_cache_scope("nous", base, key).unwrap();
    let mut rows = std::collections::BTreeMap::new();
    rows.insert(
        "openai/gpt-6.2-sol".to_owned(),
        PricingEntry {
            prompt: "0.000003".to_owned(),
            completion: "0.000015".to_owned(),
            ..PricingEntry::default()
        },
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!(hermes_providers::pricing_mirror::store_catalog(
        &profile,
        &scope,
        key,
        &rows,
        Some(&UsageBasis {
            model_id: "openai/gpt-6.2-sol".to_owned(),
            name: "GPT 6.2 Sol".to_owned(),
        }),
        now,
        Some(300.0),
    ));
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
        .find(|row| row["slug"] == "nous")
        .unwrap();
    assert_eq!(
        row["models"],
        serde_json::json!(["openai/gpt-6.2-sol"]),
        "cold CLI policy read uses the disk mirror allowlist: {row}"
    );
    assert_eq!(row["pricing"]["openai/gpt-6.2-sol"]["input"], "$3.00");
    assert_eq!(row["pricing"]["openai/gpt-6.2-sol"]["output"], "$15.00");
}
