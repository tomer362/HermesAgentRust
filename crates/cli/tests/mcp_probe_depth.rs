#![forbid(unsafe_code)]

//! CLI probe output includes resources/prompts and catalog JSON exposes validated `suggest`
//! metadata (plus preset application validation).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, argument_args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(argument_args)
        .output()
        .unwrap()
}

fn cli_with_catalog(state: &Path, catalog: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HERMES_OPTIONAL_MCPS", catalog)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn mcp_test_prints_resources_and_prompts_discovered() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../tools/tests/fake_mcp_server.py")
        .display()
        .to_string();
    let profile = seed(
        &state,
        &format!(
            "model:\n  default: safe-model\nmcp_servers:\n  full:\n    command: python3\n    args: [{}]\n    env:\n      FAKE_MCP_MODE: full\n",
            serde_json::to_string(&script).unwrap()
        ),
    );
    let output = cli(&state, &["mcp", "test", "full"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Tools discovered:"), "{text}");
    assert!(text.contains("Resources discovered: 2"), "{text}");
    assert!(text.contains("files://readme"), "{text}");
    assert!(text.contains("Prompts discovered: 2"), "{text}");
    assert!(text.contains("greet"), "{text}");
    assert!(profile.join("config.yaml").is_file());

    // configure still probes and shows the tool list.
    let configured = cli(&state, &["mcp", "configure", "full"]);
    assert!(configured.status.success(), "{}", stderr(&configured));
    assert!(stdout(&configured).contains("Currently 6/6 tools enabled"));
}

#[test]
fn catalog_json_exposes_suggest_metadata_and_rejects_bad_suggest() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let catalog = temporary.path().join("optional-mcps");
    std::fs::create_dir_all(&catalog).unwrap();
    seed(&state, "model:\n  default: safe-model\n");
    for (dir, body) in [
        (
            "demo",
            "manifest_version: 1\nname: demo\ndescription: Demo\ntransport: {type: stdio, command: npx, args: [demo]}\nauth: {type: none}\nsuggest:\n  keywords: [\"Demo \"]\n  hosts: [\".Example.com\"]\n  applications: [Blender]\n  examples: [\"Create a scene.\"]\n  requires_app: true\n",
        ),
        (
            "bad",
            "manifest_version: 1\nname: bad\ndescription: Bad\ntransport: {type: stdio, command: npx}\nauth: {type: none}\nsuggest: {keywords: [x], applications: [\"/Applications/Blender.app\"]}\n",
        ),
    ] {
        let entry = catalog.join(dir);
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join("manifest.yaml"), body).unwrap();
    }
    let listed = cli_with_catalog(&state, &catalog, &["mcp", "catalog", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["name"], "demo");
    assert_eq!(rows[0]["suggest"]["keywords"], serde_json::json!(["demo"]));
    assert_eq!(
        rows[0]["suggest"]["hosts"],
        serde_json::json!(["example.com"])
    );
    assert_eq!(
        rows[0]["suggest"]["applications"],
        serde_json::json!(["Blender"])
    );
    assert_eq!(rows[0]["suggest"]["requires_app"], true);
    assert!(stderr(&listed).contains("suggest"), "{}", stderr(&listed));

    // Unknown preset is reported before any probe/save.
    let preset = cli(&state, &["mcp", "add", "x", "--preset", "nope"]);
    let text = stdout(&preset);
    assert!(text.contains("Unknown MCP preset: nope"), "{text}");
    assert!(text.contains("Available presets: codex"), "{text}");
}
