#![forbid(unsafe_code)]

//! Scripted-stdin tests for the interactive CLI pickers and configuration workflows:
//! `hermes model` (provider/model/alias/auth/custom endpoint/reasoning/Nous login),
//! `hermes moa configure`, `hermes fallback add`, `hermes config migrate` prompts and the bounded
//! `hermes setup` sections. No sleeps: every network interaction is a loopback server answered on
//! the first request.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use axum::extract::{Form, State};
use axum::routing::post;
use axum::{Json, Router};
use hermes_config::document::{get_path, parse_document};
use serde_json::{Value, json};
use tempfile::TempDir;

fn clean_env(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let name = name.to_string_lossy().to_string();
        let upper = name.to_uppercase();
        let remove = upper.starts_with("HERMES_")
            || upper.ends_with("_API_KEY")
            || upper.ends_with("_TOKEN")
            || upper.ends_with("_KEY")
            || upper.ends_with("_BASE_URL")
            || upper.contains("API_KEY")
            || matches!(
                upper.as_str(),
                "OPENAI_API_KEY"
                    | "OPENAI_BASE_URL"
                    | "OPENAI_MODEL"
                    | "LLM_MODEL"
                    | "ANTHROPIC_API_KEY"
                    | "ANTHROPIC_TOKEN"
                    | "CLAUDE_CODE_OAUTH_TOKEN"
                    | "CLAUDE_CONFIG_DIR"
                    | "CODEX_HOME"
                    | "AWS_ACCESS_KEY_ID"
                    | "AWS_SECRET_ACCESS_KEY"
                    | "AWS_SESSION_TOKEN"
                    | "AWS_PROFILE"
                    | "AWS_BEARER_TOKEN_BEDROCK"
                    | "GOOGLE_APPLICATION_CREDENTIALS"
                    | "GOOGLE_OAUTH_ACCESS_TOKEN"
                    | "GOOGLE_API_KEY"
                    | "GEMINI_API_KEY"
                    | "LM_API_KEY"
                    | "LM_BASE_URL"
            );
        if remove {
            command.env_remove(&name);
        }
    }
}

fn hermes_in(state: &Path, arguments: &[&str], input: &str) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    clean_env(&mut command);
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

fn seed(state: &Path, config: &str, env: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    std::fs::write(profile.join(".env"), env).unwrap();
    profile
}

fn config(profile: &Path) -> Value {
    parse_document(&std::fs::read_to_string(profile.join("config.yaml")).unwrap()).unwrap()
}

fn env_text(profile: &Path) -> String {
    std::fs::read_to_string(profile.join(".env")).unwrap_or_default()
}

#[test]
fn model_picker_accepts_provider_alias_and_saves_reasoning() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: openrouter\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let output = hermes_in(&state, &["model"], "deepseek\n1\n4\n");
    let text = ok(&output);
    assert!(text.contains("Select a provider:"), "{text}");
    assert!(
        text.contains("DeepSeek (deepseek)  (authenticated)"),
        "{text}"
    );
    assert!(
        text.contains("Saved default model: deepseek-flash (deepseek)"),
        "{text}"
    );
    assert!(text.contains("Reasoning effort set to: high"), "{text}");
    let stored = config(&profile);
    assert_eq!(stored["model"]["default"], "deepseek-flash");
    assert_eq!(stored["model"]["provider"], "deepseek");
    assert_eq!(stored["model"]["base_url"], "https://api.deepseek.com/v1");
    assert_eq!(stored["agent"]["reasoning_effort"], "high");
}

#[test]
fn model_picker_invalid_input_retries_and_blank_keeps_current() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: deepseek\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let invalid = hermes_in(&state, &["model"], "999\nnope\n");
    let text = ok(&invalid);
    assert!(text.contains("Please enter 1-"), "{text}");
    assert!(
        text.contains("Please enter a number or provider name"),
        "{text}"
    );
    assert!(text.contains("No change."), "{text}");
    assert_eq!(config(&profile)["model"]["default"], "old-model");

    let skipped = hermes_in(&state, &["model"], "\n\n");
    let text = ok(&skipped);
    assert!(text.contains("No change."), "{text}");
    let stored = config(&profile);
    assert_eq!(stored["model"]["default"], "old-model");
    assert_eq!(stored["model"]["provider"], "deepseek");

    let eof = hermes_in(&state, &["model"], "");
    let text = ok(&eof);
    assert!(text.contains("No change."), "{text}");
}

#[test]
fn model_picker_prompts_for_missing_api_key_and_can_clear_existing_key() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: openrouter\n",
        "",
    );
    let output = hermes_in(&state, &["model"], "deepseek\nsk-new-key\n1\n");
    let text = ok(&output);
    assert!(text.contains("No DeepSeek API key configured."), "{text}");
    assert!(text.contains("API key saved."), "{text}");
    assert!(
        text.contains("Saved default model: deepseek-flash (deepseek)"),
        "{text}"
    );
    assert!(env_text(&profile).contains("DEEPSEEK_API_KEY=sk-new-key"));
    assert_eq!(config(&profile)["model"]["provider"], "deepseek");

    let cleared = hermes_in(&state, &["model"], "deepseek\nc\n");
    let text = ok(&cleared);
    assert!(text.contains("API key cleared."), "{text}");
    assert!(text.contains("No change."), "{text}");
    assert_eq!(config(&profile)["model"]["provider"], "deepseek");
    assert_eq!(config(&profile)["model"]["default"], "deepseek-flash");
    assert!(
        env_text(&profile).contains("DEEPSEEK_API_KEY="),
        "{:?}",
        env_text(&profile)
    );

    // Replace flow updates the stored key and proceeds to the model menu.
    std::fs::write(
        profile.join(".env"),
        "DEEPSEEK_API_KEY=sk-old-secret-value\n",
    )
    .unwrap();
    let replaced = hermes_in(&state, &["model"], "deepseek\nr\nsk-replaced-key\n1\n");
    let text = ok(&replaced);
    assert!(text.contains("API key updated."), "{text}");
    assert!(!text.contains("sk-old-secret-value"), "{text}");
    assert!(env_text(&profile).contains("DEEPSEEK_API_KEY=sk-replaced-key"));
}

#[test]
fn model_picker_custom_endpoint_collects_url_key_mode_model_context_and_reasoning() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state, "{}\n", "");
    let output = hermes_in(
        &state,
        &["model"],
        "custom\nhttps://api.example.com/v1\nsk-custom-key\n2\ngpt-4o-mini\n128k\nExample\n4\n",
    );
    let text = ok(&output);
    assert!(
        text.contains("Custom OpenAI-compatible endpoint configuration:"),
        "{text}"
    );
    assert!(text.contains("  API mode: chat_completions"), "{text}");
    assert!(
        text.contains("Saved default model: gpt-4o-mini (custom)"),
        "{text}"
    );
    let stored = config(&profile);
    let env_name = hermes_config::secret_refs::endpoint_api_key_env("https://api.example.com/v1");
    assert_eq!(stored["model"]["default"], "gpt-4o-mini");
    assert_eq!(stored["model"]["provider"], "custom");
    assert_eq!(stored["model"]["base_url"], "https://api.example.com/v1");
    assert_eq!(stored["model"]["api_mode"], "chat_completions");
    assert_eq!(
        stored["model"]["api_key"],
        format!("${{{env_name}}}"),
        "{stored}"
    );
    assert_eq!(stored["agent"]["reasoning_effort"], "high");
    let providers = stored["custom_providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1, "{stored}");
    assert_eq!(providers[0]["name"], "Example");
    assert_eq!(providers[0]["base_url"], "https://api.example.com/v1");
    assert_eq!(providers[0]["key_env"], env_name);
    assert_eq!(providers[0]["model"], "gpt-4o-mini");
    assert_eq!(providers[0]["api_mode"], "chat_completions");
    assert_eq!(
        providers[0]["models"]["gpt-4o-mini"]["context_length"],
        128_000
    );
    assert!(providers[0].get("api_key").is_none(), "{providers:?}");
    let config_text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!config_text.contains("sk-custom-key"), "{config_text}");
    assert!(env_text(&profile).contains(&format!("{env_name}=sk-custom-key")));
}

#[test]
fn model_picker_custom_endpoint_validates_url_and_cancels() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state, "{}\n", "");
    let invalid = hermes_in(&state, &["model"], "custom\nnot-a-url\n");
    let text = ok(&invalid);
    assert!(
        text.contains("Invalid URL: not-a-url (must start with http:// or https://)"),
        "{text}"
    );
    assert!(config(&profile).get("model").is_none());
    assert!(config(&profile).get("custom_providers").is_none());

    let local = hermes_in(
        &state,
        &["model"],
        "custom\nhttp://localhost:11434\n\ny\n2\nllama3\n4k\nLocal Box\n9\n",
    );
    let text = ok(&local);
    assert!(
        text.contains("Did you mean to add /v1 at the end?"),
        "{text}"
    );
    assert!(
        text.contains("Updated URL: http://localhost:11434/v1"),
        "{text}"
    );
    assert!(
        text.contains("Saved default model: llama3 (custom)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["base_url"], "http://localhost:11434/v1");
    assert_eq!(
        stored["custom_providers"][0]["models"]["llama3"]["context_length"],
        4000
    );
}

#[test]
fn model_picker_existing_custom_provider_preserves_env_reference() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: openrouter\ncustom_providers:\n  - name: Example Provider\n    base_url: https://api.example-provider.test/v1\n    api_key: ${EXAMPLE_PROVIDER_API_KEY}\n    model: saved-model\n    models:\n      saved-model: {}\n      second-model: {}\n",
        "EXAMPLE_PROVIDER_API_KEY=sk-live-example-provider\n",
    );
    let output = hermes_in(&state, &["model"], "example provider\n2\n");
    let text = ok(&output);
    assert!(text.contains("Provider: Example Provider"), "{text}");
    assert!(
        text.contains("Saved default model: second-model (custom)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "custom");
    assert_eq!(stored["model"]["default"], "second-model");
    assert_eq!(
        stored["model"]["base_url"],
        "https://api.example-provider.test/v1"
    );
    assert_eq!(stored["model"]["api_key"], "${EXAMPLE_PROVIDER_API_KEY}");
    assert_eq!(stored["custom_providers"][0]["model"], "second-model");
    let config_text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(
        !config_text.contains("sk-live-example-provider"),
        "{config_text}"
    );
}

#[test]
fn model_picker_providers_dict_entry_keeps_key_env_and_updates_default_model() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: openrouter\nproviders:\n  crs-henkee:\n    name: CRS Henkee\n    base_url: https://crs.example.test/v1\n    key_env: HERMES_CRS_HENKEE_KEY\n    transport: anthropic_messages\n    model: claude-opus-4-7\n    default_model: claude-opus-4-7\ncustom_providers: []\n",
        "HERMES_CRS_HENKEE_KEY=cr_live_secret_xyz\n",
    );
    let output = hermes_in(&state, &["model"], "crs-henkee\n1\n");
    let text = ok(&output);
    assert!(
        text.contains("Saved default model: claude-opus-4-7 (custom:crs-henkee)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "custom:crs-henkee");
    assert_eq!(stored["model"]["default"], "claude-opus-4-7");
    assert_eq!(
        stored["providers"]["crs-henkee"]["default_model"],
        "claude-opus-4-7"
    );
    assert_eq!(
        stored["providers"]["crs-henkee"]["key_env"],
        "HERMES_CRS_HENKEE_KEY"
    );
    assert!(stored["providers"]["crs-henkee"].get("api_key").is_none());
    assert!(stored["model"].get("api_key").is_none(), "{stored}");
    let config_text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!config_text.contains("cr_live_secret_xyz"), "{config_text}");
}

#[test]
fn model_picker_resolves_model_aliases_and_custom_models() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old-model\n  provider: deepseek\n  aliases:\n    ds: deepseek/deepseek-v4-flash\nmodel_aliases:\n  local-box:\n    model: qwen3\n    provider: custom\n    base_url: http://localhost:8080/v1\n    key_env: LOCAL_BOX_KEY\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\nLOCAL_BOX_KEY=sk-local-key\n",
    );
    let alias = hermes_in(&state, &["model"], "deepseek\nlocal-box\n");
    let text = ok(&alias);
    assert!(
        text.contains("Saved default model: qwen3 (custom)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "custom");
    assert_eq!(stored["model"]["default"], "qwen3");
    assert_eq!(stored["model"]["base_url"], "http://localhost:8080/v1");
    assert_eq!(stored["model"]["api_key"], "${LOCAL_BOX_KEY}");
    assert!(
        !std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("sk-local-key")
    );

    let custom_model = hermes_in(&state, &["model"], "deepseek\n3\nmy-custom-model\n");
    let text = ok(&custom_model);
    assert!(
        text.contains("Saved default model: my-custom-model (deepseek)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "deepseek");
    assert_eq!(stored["model"]["default"], "my-custom-model");
    assert_eq!(stored["model"]["base_url"], "https://api.deepseek.com/v1");
    assert!(stored["model"].get("api_key").is_none(), "{stored}");
}

#[test]
fn model_picker_hides_excluded_providers_and_stops_logged_out_oauth() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old\n  provider: deepseek\nmodel_catalog:\n  excluded_providers: [openrouter]\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let excluded = hermes_in(&state, &["model"], "openrouter\ncancel\n");
    let text = ok(&excluded);
    assert!(!text.contains("OpenRouter (openrouter)"), "{text}");
    assert!(
        text.contains("Please enter a number or provider name"),
        "{text}"
    );
    assert!(text.contains("No change."), "{text}");

    let oauth = hermes_in(&state, &["model"], "openai-codex\n");
    let text = ok(&oauth);
    assert!(
        text.contains("Not logged into ChatGPT or Codex Subscription. Run `hermes auth add openai-codex` to sign in."),
        "{text}"
    );
    assert!(text.contains("No change."), "{text}");
    assert_eq!(config(&profile)["model"]["default"], "old");
}

#[test]
fn moa_configure_updates_default_preset_and_preserves_extra_fields() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "auth:\n  adopt_external_logins: false\nmodel:\n  provider: openrouter\nmoa:\n  default_preset: default\n  presets:\n    default:\n      enabled: false\n      timeout: 45\n      reference_models:\n        - provider: old\n          model: old\n          enabled: false\n      aggregator:\n        provider: old\n        model: old\n",
        "OPENROUTER_API_KEY=sk-or-test\n",
    );
    let output = hermes_in(&state, &["moa", "configure"], "1\n1\n\n1\n2\n");
    let text = ok(&output);
    assert!(text.contains("Configure MoA preset: default"), "{text}");
    assert!(text.contains("Saved MoA preset: default"), "{text}");
    assert!(text.contains("Mixture of Agents presets"), "{text}");
    let stored = config(&profile);
    let preset = &stored["moa"]["presets"]["default"];
    assert_eq!(preset["enabled"], false);
    assert_eq!(preset["timeout"], 45);
    let refs = preset["reference_models"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{preset}");
    assert_eq!(refs[0]["provider"], "openrouter");
    assert!(refs[0]["model"].is_string());
    assert_eq!(refs[0]["enabled"], false);
    assert_eq!(preset["aggregator"]["provider"], "openrouter");
    assert!(preset["aggregator"]["model"].is_string());
    assert_ne!(refs[0]["model"], preset["aggregator"]["model"]);

    // Adding a named preset copies the selected preset as its base and keeps the active default.
    let added = hermes_in(&state, &["moa", "configure", "review"], "1\n2\n\n1\n1\n");
    let text = ok(&added);
    assert!(text.contains("Configure MoA preset: review"), "{text}");
    assert!(text.contains("Saved MoA preset: review"), "{text}");
    let stored = config(&profile);
    assert_eq!(stored["moa"]["default_preset"], "default");
    assert_eq!(stored["moa"]["presets"]["review"]["timeout"], 45);
    assert_eq!(
        stored["moa"]["presets"]["review"]["reference_models"][0]["model"],
        stored["moa"]["presets"]["default"]["aggregator"]["model"]
    );
}

#[test]
fn moa_configure_reports_missing_configured_providers() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state, "auth:\n  adopt_external_logins: false\n", "");
    let output = hermes_in(&state, &["moa", "configure"], "");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("No configured model providers found. Run `hermes model` first."),
        "{}",
        stderr(&output)
    );
}

#[test]
fn fallback_add_validates_primary_duplicates_and_custom_models() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: primary-model\n  provider: deepseek\nfallback_providers:\n  - provider: openrouter\n    model: existing\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\nOPENROUTER_API_KEY=sk-openrouter-test\n",
    );
    // Adds a new chain entry while preserving the primary model and existing chain.
    let added = hermes_in(&state, &["fallback", "add"], "deepseek\n1\n");
    let text = ok(&added);
    assert!(
        text.contains("Added fallback: deepseek-flash  (via deepseek)"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["default"], "primary-model");
    assert_eq!(stored["model"]["provider"], "deepseek");
    let chain = stored["fallback_providers"].as_array().unwrap();
    assert_eq!(chain.len(), 2, "{stored}");
    assert_eq!(chain[1]["provider"], "deepseek");
    assert_eq!(chain[1]["model"], "deepseek-flash");
    assert_eq!(chain[1]["base_url"], "https://api.deepseek.com/v1");

    // Selecting the same route as the primary is refused.
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: deepseek-flash\n  provider: deepseek\nfallback_providers:\n  - provider: openrouter\n    model: existing\n",
    )
    .unwrap();
    let same = hermes_in(&state, &["fallback", "add"], "deepseek\n1\n");
    let text = ok(&same);
    assert!(
        text.contains(
            "Selected model matches the current primary (deepseek-flash  (via deepseek))."
        ),
        "{text}"
    );
    assert!(
        text.contains("A provider cannot be a fallback for itself"),
        "{text}"
    );
    assert_eq!(
        config(&profile)["fallback_providers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Selecting an existing chain entry is skipped.
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: other\n  provider: openrouter\nfallback_providers:\n  - provider: deepseek\n    model: deepseek-flash\n",
    )
    .unwrap();
    let duplicate = hermes_in(&state, &["fallback", "add"], "deepseek\n1\n");
    let text = ok(&duplicate);
    assert!(
        text.contains(
            "deepseek-flash  (via deepseek) is already in the fallback chain \u{2014} skipped."
        ),
        "{text}"
    );
    assert_eq!(
        config(&profile)["fallback_providers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A custom model name is stored as typed.
    let custom = hermes_in(&state, &["fallback", "add"], "deepseek\n3\ncustom-model\n");
    let text = ok(&custom);
    assert!(
        text.contains("Added fallback: custom-model  (via deepseek)"),
        "{text}"
    );
    assert_eq!(
        config(&profile)["fallback_providers"][1]["model"],
        "custom-model"
    );
}

#[test]
fn fallback_add_custom_endpoint_persists_custom_provider_without_clobbering_chain() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: primary-model\n  provider: deepseek\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let output = hermes_in(
        &state,
        &["fallback", "add"],
        "custom\nhttps://api.example.com/v1\nsk-fb-key\n2\nfb-model\n\nFbEndpoint\n",
    );
    let text = ok(&output);
    assert!(
        text.contains("Added fallback: fb-model  (via custom)"),
        "{text}"
    );
    let stored = config(&profile);
    let custom = stored["custom_providers"].as_array().unwrap();
    assert_eq!(custom.len(), 1, "{stored}");
    assert_eq!(custom[0]["name"], "FbEndpoint");
    assert_eq!(custom[0]["model"], "fb-model");
    assert_eq!(stored["fallback_providers"][0]["provider"], "custom");
    assert_eq!(stored["fallback_providers"][0]["model"], "fb-model");
    assert_eq!(
        stored["fallback_providers"][0]["base_url"],
        "https://api.example.com/v1"
    );
    assert_eq!(stored["model"]["default"], "primary-model");
    assert_eq!(stored["model"]["provider"], "deepseek");
    let env_name = hermes_config::secret_refs::endpoint_api_key_env("https://api.example.com/v1");
    assert!(env_text(&profile).contains(&format!("{env_name}=sk-fb-key")));

    let eof = hermes_in(&state, &["fallback", "add"], "");
    let text = ok(&eof);
    assert!(text.contains("No fallback added."), "{text}");
}

#[test]
fn config_migrate_offers_optional_env_keys_with_scripted_stdin() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    // Pre-set every optional variable introduced through v11 except TAVILY_API_KEY so the prompt
    // is deterministic and has one key to offer.
    let env = "FIRECRAWL_API_KEY=x\nBROWSERBASE_API_KEY=x\nBROWSERBASE_PROJECT_ID=x\nFAL_KEY=x\nVOICE_TOOLS_OPENAI_KEY=x\nELEVENLABS_API_KEY=x\nWHATSAPP_ENABLED=x\nWHATSAPP_MODE=x\nWHATSAPP_ALLOWED_USERS=x\nSLACK_BOT_TOKEN=x\nSLACK_APP_TOKEN=x\nSLACK_ALLOWED_USERS=x\nTERMINAL_MODAL_MODE=x\n";
    let profile = seed(&state, "model:\n  provider: deepseek\n  default: m\n", env);
    let output = hermes_in(&state, &["config", "migrate"], "y\nsk-tavily\n");
    let text = ok(&output);
    assert!(
        text.contains("1 new optional key(s) in this update:"),
        "{text}"
    );
    assert!(text.contains("TAVILY_API_KEY"), "{text}");
    assert!(text.contains("Saved TAVILY_API_KEY"), "{text}");
    let env_text = env_text(&profile);
    assert!(env_text.contains("TAVILY_API_KEY=sk-tavily"), "{env_text}");
    assert_eq!(config(&profile)["_config_version"], 56);
}

#[test]
fn config_migrate_offers_skill_settings_and_persists_answers() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "_config_version: 55\nmodel:\n  provider: deepseek\n",
        "",
    );
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::write(
        profile.join("skills/demo/SKILL.md"),
        "---\nname: demo-skill\nmetadata:\n  hermes:\n    config:\n      - key: workspace_root\n        description: Workspace root\n        prompt: Workspace\n        default: ~/ws\n      - key: api_mode\n        description: API mode\n---\nBody.\n",
    )
    .unwrap();
    let output = hermes_in(&state, &["config", "migrate"], "y\n\nchat\n");
    let text = ok(&output);
    assert!(
        text.contains("2 skill setting(s) not configured:"),
        "{text}"
    );
    assert!(text.contains("from skill: demo-skill"), "{text}");
    assert!(text.contains("Saved workspace_root = ~/ws"), "{text}");
    assert!(text.contains("Saved api_mode = chat"), "{text}");
    let stored = config(&profile);
    assert_eq!(stored["skills"]["config"]["workspace_root"], "~/ws");
    assert_eq!(stored["skills"]["config"]["api_mode"], "chat");
    assert_eq!(stored["_config_version"], 56);
}

#[test]
fn setup_sections_configure_model_agent_and_telemetry() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  provider: openrouter\n  default: old\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let model = hermes_in(&state, &["setup", "model"], "deepseek\n1\n4\n");
    let text = ok(&model);
    assert!(text.contains("Inference Provider"), "{text}");
    assert!(
        text.contains("Model & Provider configuration complete!"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "deepseek");
    assert_eq!(stored["model"]["default"], "deepseek-flash");
    assert_eq!(stored["agent"]["reasoning_effort"], "high");

    let agent = hermes_in(&state, &["setup", "agent"], "150\noff\n0.7\n");
    let text = ok(&agent);
    assert!(
        text.contains("Agent Settings configuration complete!"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["agent"]["max_turns"], 150);
    assert_eq!(stored["display"]["tool_progress"], "off");
    assert_eq!(stored["compression"]["enabled"], true);
    assert_eq!(stored["compression"]["threshold"], 0.7);

    let telemetry = hermes_in(&state, &["setup", "telemetry"], "y\n");
    let text = ok(&telemetry);
    assert!(
        text.contains("Shared metrics sent to Nous once a day."),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["telemetry"]["shared_metrics"]["enabled"], true);
    assert_eq!(stored["telemetry"]["shared_metrics"]["send"], true);

    let off = hermes_in(&state, &["setup", "telemetry"], "n\n");
    let text = ok(&off);
    assert!(text.contains("Shared metrics off."), "{text}");
    let stored = config(&profile);
    assert_eq!(stored["telemetry"]["shared_metrics"]["enabled"], false);
    assert_eq!(stored["telemetry"]["shared_metrics"]["send"], false);
}

#[test]
fn setup_terminal_and_tools_sections_run_the_interactive_wizards() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  provider: deepseek\n  default: deepseek-flash\n",
        "",
    );
    let terminal = hermes_in(&state, &["setup", "terminal"], "2\nn\n");
    let text = ok(&terminal);
    assert!(text.contains("Select terminal backend:"), "{text}");
    assert!(
        text.contains("Terminal Backend configuration complete!"),
        "{text}"
    );
    let stored = config(&profile);
    assert_eq!(stored["terminal"]["backend"], "docker");
    assert!(env_text(&profile).contains("TERMINAL_ENV=docker"));

    // Configure CLI -> toggle file -> save -> Done.
    let tools = hermes_in(&state, &["setup", "tools"], "1\n3\ns\n5\n");
    let text = ok(&tools);
    assert!(text.contains("Hermes Tool Configuration"), "{text}");
    assert!(text.contains("Tools configuration complete!"), "{text}");
    let stored = config(&profile);
    let cli_toolsets = stored["platform_toolsets"]["cli"].as_array().unwrap();
    assert!(
        cli_toolsets
            .iter()
            .any(|name| name.as_str() == Some("file")),
        "{stored}"
    );
}

#[test]
fn setup_noninteractive_reset_and_unsupported_sections() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: old\n  provider: deepseek\nagent:\n  max_turns: 12\n",
        "",
    );
    let reset = hermes_in(&state, &["setup", "--reset", "--non-interactive"], "");
    let text = ok(&reset);
    assert!(text.contains("Configuration reset to defaults."), "{text}");
    assert!(text.contains("Non-interactive mode"), "{text}");
    assert!(
        text.contains("hermes config set model.provider custom"),
        "{text}"
    );
    let backup_dir = profile.join("backups/config");
    assert_eq!(std::fs::read_dir(&backup_dir).unwrap().count(), 1);
    let stored = config(&profile);
    assert!(stored.get("model").is_none(), "{stored}");
    assert_eq!(stored["_config_version"], 56);

    let unsupported = hermes_in(&state, &["setup", "tts"], "");
    assert_eq!(unsupported.status.code(), Some(1));
    assert!(
        stderr(&unsupported).contains("hermes setup tts is not ported yet"),
        "{}",
        stderr(&unsupported)
    );
}

#[derive(Default)]
struct Portal {
    device_requests: Mutex<Vec<Vec<(String, String)>>>,
}

async fn device_code(
    State(portal): State<Arc<Portal>>,
    Form(form): Form<Vec<(String, String)>>,
) -> Json<Value> {
    portal.device_requests.lock().unwrap().push(form);
    Json(json!({
        "device_code": "dev-123",
        "user_code": "ABCD-EFGH",
        "verification_uri": "https://portal.test/device",
        "verification_uri_complete": "https://portal.test/device?code=ABCD-EFGH",
        "expires_in": 30,
        "interval": 1,
    }))
}

async fn token(Form(form): Form<Vec<(String, String)>>) -> Json<Value> {
    assert_eq!(
        form.iter()
            .find(|(key, _)| key == "grant_type")
            .map(|(_, value)| value.as_str()),
        Some("urn:ietf:params:oauth:grant-type:device_code")
    );
    Json(json!({
        "access_token": "access-login",
        "refresh_token": "refresh-login",
        "expires_in": 3600,
        "token_type": "Bearer",
    }))
}

#[tokio::test]
async fn model_picker_nous_login_forwards_flags_and_selects_curated_model() {
    let portal = Arc::new(Portal::default());
    let app = Router::new()
        .route("/api/oauth/device/code", post(device_code))
        .route("/api/oauth/token", post(token))
        .with_state(portal.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let portal_url = format!("http://{address}");
    let inference_url = format!("http://{address}/inference/v1");

    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state, "{}\n", "");
    let args = vec![
        "--portal-url".to_owned(),
        portal_url.clone(),
        "--inference-url".to_owned(),
        inference_url.clone(),
        "--client-id".to_owned(),
        "client-x".to_owned(),
        "--scope".to_owned(),
        "scope-y".to_owned(),
        "--no-browser".to_owned(),
        "--timeout".to_owned(),
        "5".to_owned(),
    ];
    let state_for_run = state.clone();
    let output = tokio::task::spawn_blocking(move || {
        let mut all: Vec<&str> = vec!["model"];
        all.extend(args.iter().map(String::as_str));
        hermes_in(&state_for_run, &all, "nous\n1\n")
    })
    .await
    .unwrap();
    let text = ok(&output);
    assert!(
        text.contains("Not logged into Nous Portal. Starting login..."),
        "{text}"
    );
    assert!(text.contains("Signed in to Nous Portal:"), "{text}");
    assert!(text.contains("Saved default model:"), "{text}");
    let requests = portal.device_requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let form = &requests[0];
    let field = |name: &str| {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    assert_eq!(field("client_id"), "client-x");
    assert_eq!(field("scope"), "scope-y");
    let stored = config(&profile);
    assert_eq!(stored["model"]["provider"], "nous");
    assert_eq!(stored["model"]["base_url"], inference_url);
    assert!(
        stored["model"]["default"]
            .as_str()
            .is_some_and(|m| !m.is_empty())
    );
    let auth_text = std::fs::read_to_string(profile.join("auth.json")).unwrap();
    let auth: Value = serde_json::from_str(&auth_text).unwrap();
    assert_eq!(auth["providers"]["nous"]["access_token"], "access-login");
    assert_eq!(auth["providers"]["nous"]["client_id"], "client-x");
    assert_eq!(auth["providers"]["nous"]["scope"], "scope-y");
}

#[test]
fn model_json_noninteractive_surface_remains_available() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(
        &state,
        "model:\n  default: safe-model\n  provider: deepseek\n",
        "DEEPSEEK_API_KEY=sk-deepseek-test\n",
    );
    let output = hermes_in(&state, &["model", "--json"], "");
    let text = ok(&output);
    let data: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(data["model"], "safe-model");
    assert_eq!(data["provider"], "deepseek");
    let row = data["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "deepseek")
        .unwrap();
    assert_eq!(row["authenticated"], true);
    assert_eq!(row["is_current"], true);
    // JSON mode never opens an interactive prompt or changes the config.
    assert_eq!(config(&profile)["model"]["default"], "safe-model");
    let _ = get_path(&config(&profile), "model.default").unwrap();
}
