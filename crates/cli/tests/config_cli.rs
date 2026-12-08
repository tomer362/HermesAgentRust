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
        .arg("config")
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

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "# TOP COMMENT\nmodel:\n  provider: test   # pinned\n  default: some-model\napprovals:\n  mode: \"off\"   # quoted\n",
    )
    .unwrap();
    std::fs::write(
        profile.join(".env"),
        "# env comment\nOPENROUTER_API_KEY=old-key\n",
    )
    .unwrap();
    profile
}

#[test]
fn paths_and_defaults_are_reported() {
    let temp = TempDir::new().unwrap();
    // The CLI reports resolved paths; macOS temp dirs sit behind the `/var` symlink.
    let state = temp.path().canonicalize().unwrap().join("home");
    let profile = seed(&state);

    let path = cli(&state, &["path"]);
    assert!(path.status.success());
    assert_eq!(
        stdout(&path).trim(),
        profile.join("config.yaml").display().to_string()
    );

    let env_path = cli(&state, &["env-path"]);
    assert!(env_path.status.success());
    assert_eq!(
        stdout(&env_path).trim(),
        profile.join(".env").display().to_string()
    );

    let backend = cli(&state, &["get", "terminal.backend"]);
    assert!(backend.status.success(), "{}", stderr(&backend));
    assert_eq!(stdout(&backend).trim(), "local");

    let max_turns = cli(&state, &["get", "agent.max_turns"]);
    assert!(max_turns.status.success());
    assert_eq!(stdout(&max_turns).trim(), "null");
}

#[test]
fn set_get_and_unset_nested_keys_preserve_comments() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let set = cli(&state, &["set", "model.provider", "auto"]);
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(stdout(&set).contains("\u{2713} Set model.provider = auto"));

    let get = cli(&state, &["get", "model.provider"]);
    assert!(get.status.success());
    assert_eq!(stdout(&get).trim(), "auto");

    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("# TOP COMMENT"));
    assert!(text.contains("# pinned"));
    assert!(text.contains("# quoted"));
    assert!(text.contains("provider: auto   # pinned"));

    let unset = cli(&state, &["unset", "model.provider"]);
    assert!(unset.status.success(), "{}", stderr(&unset));
    assert!(stdout(&unset).contains("\u{2713} Unset model.provider"));
    let get = cli(&state, &["get", "model.provider"]);
    assert!(!get.status.success());
    assert!(stderr(&get).contains("Config key not set"));

    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("# TOP COMMENT"));
    assert!(!text.contains("provider:"));
}

#[test]
fn structured_literals_and_json_output_round_trip() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let set = cli(
        &state,
        &[
            "set",
            "platform_toolsets.line",
            r#"["clarify", "file", "web"]"#,
        ],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    let get = cli(&state, &["get", "platform_toolsets.line", "--json"]);
    assert!(get.status.success(), "{}", stderr(&get));
    let value: serde_json::Value = serde_json::from_str(stdout(&get).trim()).unwrap();
    assert_eq!(value, serde_json::json!(["clarify", "file", "web"]));

    let mapping = cli(
        &state,
        &["set", "mcp_servers.demo.env", r#"{"terminal": "off"}"#],
    );
    assert!(mapping.status.success(), "{}", stderr(&mapping));
    let get = cli(&state, &["get", "mcp_servers.demo.env", "--json"]);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(stdout(&get).trim()).unwrap(),
        serde_json::json!({"terminal": "off"})
    );

    let invalid = cli(&state, &["set", "platform_toolsets.line", r#"["unclosed"#]);
    assert!(!invalid.status.success());
    assert!(stderr(&invalid).contains("not valid YAML/JSON"));
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("clarify"));
}

#[test]
fn credentials_are_masked_unless_raw() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let set = cli(
        &state,
        &["set", "model.api_key", "sk-or-v1-abcdefghijklmnop"],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(stdout(&set).contains("sk-o...mnop"));

    let masked = cli(&state, &["get", "model.api_key"]);
    assert_eq!(stdout(&masked).trim(), "sk-o...mnop");
    let raw = cli(&state, &["get", "model.api_key", "--raw"]);
    assert_eq!(stdout(&raw).trim(), "sk-or-v1-abcdefghijklmnop");

    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("sk-or-v1-abcdefghijklmnop"));
}

#[test]
fn environment_settings_route_to_the_profile_env_file() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let set = cli(
        &state,
        &["set", "OPENROUTER_API_KEY", "sk-or-v1-newsecretvalue"],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    let text = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(text.contains("# env comment"));
    assert!(text.contains("OPENROUTER_API_KEY=sk-or-v1-newsecretvalue"));
    assert!(!text.contains("old-key"));

    let get = cli(&state, &["get", "OPENROUTER_API_KEY"]);
    assert_eq!(stdout(&get).trim(), "sk-o...alue");
    let raw = cli(&state, &["get", "OPENROUTER_API_KEY", "--raw"]);
    assert_eq!(stdout(&raw).trim(), "sk-or-v1-newsecretvalue");

    let unset = cli(&state, &["unset", "OPENROUTER_API_KEY"]);
    assert!(unset.status.success(), "{}", stderr(&unset));
    let text = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(!text.contains("OPENROUTER_API_KEY"));
    assert!(text.contains("# env comment"));

    let refused = cli(&state, &["set", "PATH", "/tmp"]);
    assert!(!refused.status.success());
}

#[test]
fn bare_model_redirects_and_sections_need_force() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let redirect = cli(&state, &["set", "model", "new-model"]);
    assert!(redirect.status.success(), "{}", stderr(&redirect));
    assert!(stdout(&redirect).contains("Redirecting bare 'model' to 'model.default'"));
    let get = cli(&state, &["get", "model.default"]);
    assert_eq!(stdout(&get).trim(), "new-model");
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("provider: test"));

    let refused = cli(&state, &["set", "model", r#"{"default": "x"}"#]);
    assert!(!refused.status.success());
    let forced = cli(&state, &["set", "--force", "model", r#"{"default": "x"}"#]);
    assert!(forced.status.success(), "{}", stderr(&forced));
    let get = cli(&state, &["get", "model.default"]);
    assert_eq!(stdout(&get).trim(), "x");
}

#[test]
fn check_lists_missing_optional_env_and_schema_keys() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);

    let output = cli(&state, &["check"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Configuration Status"));
    assert!(text.contains("OPENROUTER_API_KEY"));
    assert!(text.contains("new config option(s) available"));
}

#[test]
fn migrate_fills_missing_schema_keys_and_stamps_the_version() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let output = cli(&state, &["migrate"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Configuration updated"),
        "{}",
        stdout(&output)
    );

    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("_config_version: 56"), "{text}");
    assert!(text.contains("terminal:"), "{text}");
    assert!(text.contains("provider: test"), "{text}");
    assert!(text.contains("# TOP COMMENT"), "{text}");
    assert!(text.contains("# pinned"), "{text}");

    let again = cli(&state, &["migrate"]);
    assert!(again.status.success(), "{}", stderr(&again));
    assert!(stdout(&again).contains("up to date"), "{}", stdout(&again));
}
