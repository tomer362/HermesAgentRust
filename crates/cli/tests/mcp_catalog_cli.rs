use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_config::document::{get_path, parse_document};
use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, catalog: &Path, arguments: &[&str]) -> Output {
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

fn write_manifest(catalog: &Path, dir: &str, body: &str) {
    let entry = catalog.join(dir);
    std::fs::create_dir_all(&entry).unwrap();
    std::fs::write(entry.join("manifest.yaml"), body).unwrap();
}

fn config(profile: &Path) -> Value {
    parse_document(&std::fs::read_to_string(profile.join("config.yaml")).unwrap()).unwrap()
}

#[test]
fn catalog_presets_install_env_boundary_and_quarantine_logout() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let catalog = temporary.path().join("optional-mcps");
    std::fs::create_dir_all(&catalog).unwrap();
    let profile = seed(&state, "model:\n  default: safe-model\n");

    write_manifest(
        &catalog,
        "demo",
        r#"
manifest_version: 1
name: demo
description: Demo MCP server
source: https://example.test/demo
transport:
  type: stdio
  command: npx
  args: ["-y", "demo-mcp"]
auth:
  type: none
tools:
  default_enabled: ["echo"]
"#,
    );
    write_manifest(
        &catalog,
        "keyed",
        r#"
manifest_version: 1
name: keyed
description: Keyed HTTP MCP
transport:
  type: http
  url: "https://mcp.example.test/mcp"
auth:
  type: api_key
  env:
    - name: MCP_KEYED_API_KEY
      prompt: API key
      secret: true
"#,
    );
    write_manifest(
        &catalog,
        "oauth",
        r#"
manifest_version: 1
name: oauth
description: OAuth HTTP MCP
transport:
  type: http
  url: "https://mcp.example.test/mcp"
auth:
  type: oauth
  oauth:
    client_id: pre-registered
    scope: read
  env:
    - name: OAUTH_PUBLIC_LABEL
      prompt: Label
      secret: false
      default: "demo-label"
"#,
    );
    write_manifest(
        &catalog,
        "gitty",
        r#"
manifest_version: 1
name: gitty
description: Git backed
transport: {type: stdio, command: "${INSTALL_DIR}/run"}
auth: {type: none}
install:
  type: git
  url: https://example.test/repo.git
  ref: main
"#,
    );
    write_manifest(
        &catalog,
        "future",
        "manifest_version: 9\nname: future\ndescription: Future\ntransport: {type: stdio, command: x}\n",
    );

    // Built-in presets command.
    let presets = cli(&state, &catalog, &["mcp", "presets", "--json"]);
    assert!(presets.status.success(), "{}", stderr(&presets));
    let rows: Value = serde_json::from_str(&stdout(&presets)).unwrap();
    assert_eq!(rows[0]["name"], "codex");
    assert_eq!(rows[0]["command"], "codex");
    assert_eq!(rows[0]["args"], serde_json::json!(["mcp-server"]));
    let human_presets = cli(&state, &catalog, &["mcp", "presets"]);
    assert!(stdout(&human_presets).contains("MCP Presets:"));
    assert!(stdout(&human_presets).contains("codex"));

    // Catalog listing skips future/invalid manifests with diagnostics and reports metadata.
    let listed = cli(&state, &catalog, &["mcp", "catalog", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    let names: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["demo", "gitty", "keyed", "oauth"]);
    let keyed = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "keyed")
        .unwrap();
    assert_eq!(keyed["transport"], "http");
    assert_eq!(keyed["auth"], "api_key");
    assert_eq!(keyed["requires"], serde_json::json!(["MCP_KEYED_API_KEY"]));
    assert_eq!(keyed["installed"], false);
    assert!(
        stderr(&listed).contains("manifest_version 9 unsupported"),
        "{}",
        stderr(&listed)
    );
    let human = cli(&state, &catalog, &["mcp", "catalog"]);
    assert!(stdout(&human).contains("MCP Catalog:"));
    assert!(stdout(&human).contains("demo"));

    // Install a stdio manifest with manifest tool defaults.
    let installed = cli(&state, &catalog, &["mcp", "install", "demo"]);
    assert!(installed.status.success(), "{}", stderr(&installed));
    let stored = config(&profile);
    let demo = get_path(&stored, "mcp_servers.demo").unwrap().unwrap();
    assert_eq!(demo["command"], "npx");
    assert_eq!(demo["args"], serde_json::json!(["-y", "demo-mcp"]));
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["tools"]["include"], serde_json::json!(["echo"]));
    assert!(stdout(&installed).contains("Installed 'demo'"));

    // Reinstall preserves the user's prior tool selection.
    let raw = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    let updated = hermes_config::document::set_text(
        &raw,
        "mcp_servers.demo.tools.include",
        &serde_json::json!(["custom"]),
        false,
    )
    .unwrap();
    std::fs::write(profile.join("config.yaml"), updated).unwrap();
    let reinstalled = cli(&state, &catalog, &["mcp", "install", "demo"]);
    assert!(reinstalled.status.success(), "{}", stderr(&reinstalled));
    let stored = config(&profile);
    assert_eq!(
        *get_path(&stored, "mcp_servers.demo.tools.include")
            .unwrap()
            .unwrap(),
        serde_json::json!(["custom"])
    );

    // Missing api_key env fails without saving; --env writes only the secret ref to config.
    let missing = cli(&state, &catalog, &["mcp", "install", "keyed"]);
    assert!(!missing.status.success());
    let combined = format!("{}{}", stdout(&missing), stderr(&missing));
    assert!(combined.contains("MCP_KEYED_API_KEY"), "{combined}");
    assert!(
        get_path(&config(&profile), "mcp_servers.keyed")
            .unwrap()
            .is_none()
    );

    let keyed_install = cli(
        &state,
        &catalog,
        &[
            "mcp",
            "install",
            "keyed",
            "--env",
            "MCP_KEYED_API_KEY=super-secret-value",
        ],
    );
    assert!(keyed_install.status.success(), "{}", stderr(&keyed_install));
    let raw = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(!raw.contains("super-secret-value"), "{raw}");
    let stored = parse_document(&raw).unwrap();
    assert_eq!(
        *get_path(&stored, "mcp_servers.keyed.headers.Authorization")
            .unwrap()
            .unwrap(),
        serde_json::json!("Bearer ${MCP_KEYED_API_KEY}")
    );
    let env_file = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(
        env_file.contains("MCP_KEYED_API_KEY=super-secret-value"),
        "{env_file}"
    );

    // OAuth manifest pins the pre-registered oauth block and inlines non-secret defaults.
    let oauth_install = cli(&state, &catalog, &["mcp", "install", "oauth"]);
    assert!(oauth_install.status.success(), "{}", stderr(&oauth_install));
    let stored = config(&profile);
    assert_eq!(
        *get_path(&stored, "mcp_servers.oauth.auth")
            .unwrap()
            .unwrap(),
        serde_json::json!("oauth")
    );
    assert_eq!(
        *get_path(&stored, "mcp_servers.oauth.oauth.client_id")
            .unwrap()
            .unwrap(),
        serde_json::json!("pre-registered")
    );
    assert_eq!(
        *get_path(&stored, "mcp_servers.oauth.oauth.scope")
            .unwrap()
            .unwrap(),
        serde_json::json!("read")
    );
    assert!(stdout(&oauth_install).contains("hermes mcp login oauth"));

    // Catalog flags installed/enabled state.
    let listed = cli(&state, &catalog, &["mcp", "catalog", "--json"]);
    let rows: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    let demo = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "demo")
        .unwrap();
    assert_eq!(demo["installed"], true);
    assert_eq!(demo["enabled"], true);

    // Unknown catalog entries fail cleanly; git-backed entries need a real git binary on PATH.
    let unknown = cli(&state, &catalog, &["mcp", "install", "missing"]);
    assert!(!unknown.status.success());
    assert!(
        format!("{}{}", stdout(&unknown), stderr(&unknown)).contains("Unknown MCP catalog entry")
    );
    let empty_bin = temporary.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let git = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["mcp", "install", "gitty"])
        .env("HERMES_OPTIONAL_MCPS", &catalog)
        .env("PATH", &empty_bin)
        .output()
        .unwrap();
    assert!(!git.status.success());
    let merged = format!("{}{}", stdout(&git), stderr(&git));
    assert!(merged.contains("git is required"), "{merged}");
    assert!(
        get_path(&config(&profile), "mcp_servers.gitty")
            .unwrap()
            .is_none()
    );

    // Logout clears a quarantined token record along with client/metadata state.
    let token_dir = profile.join("mcp-tokens");
    std::fs::create_dir_all(&token_dir).unwrap();
    let quarantine = token_dir.join("demo.quarantine.json");
    std::fs::write(&quarantine, r#"{"reason":"HTTP 400: invalid_grant"}"#).unwrap();
    let logout = cli(&state, &catalog, &["mcp", "logout", "demo"]);
    assert!(logout.status.success(), "{}", stderr(&logout));
    assert!(!quarantine.exists());
    assert!(stdout(&logout).contains("Removed OAuth tokens/client for 'demo'"));
}

#[test]
fn bare_mcp_prints_catalog_picker_table_when_non_interactive() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let catalog = temporary.path().join("optional-mcps");
    std::fs::create_dir_all(&catalog).unwrap();
    seed(
        &state,
        "model:\n  default: safe-model\nmcp_servers:\n  local:\n    command: local-server\n    enabled: false\n",
    );
    write_manifest(
        &catalog,
        "demo",
        "manifest_version: 1\nname: demo\ndescription: Demo MCP server\ntransport: {type: stdio, command: npx}\nauth: {type: none}\n",
    );
    let output = cli(&state, &catalog, &["mcp"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("MCP Catalog + configured servers:"), "{text}");
    assert!(text.contains("available"), "{text}");
    assert!(text.contains("demo"), "{text}");
    assert!(text.contains("local"), "{text}");
    assert!(text.contains("custom \u{2014} disabled"), "{text}");
}

#[cfg(unix)]
#[test]
fn git_bootstrap_install_clones_bootstraps_and_replaces_existing_clone() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let catalog = temporary.path().join("optional-mcps");
    std::fs::create_dir_all(&catalog).unwrap();
    let profile = seed(&state, "model:\n  default: safe-model\n");
    let bin = temporary.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git_log = temporary.path().join("git.log");
    let fake_git = bin.join("git");
    std::fs::write(
        &fake_git,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nif [ \"$1\" = \"clone\" ]; then\n  for last; do :; done\n  mkdir -p \"$last\"\n  printf cloned > \"$last/cloned.txt\"\nfi\nexit 0\n",
            git_log.display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&fake_git).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake_git, permissions).unwrap();

    write_manifest(
        &catalog,
        "gitty",
        r#"
manifest_version: 1
name: gitty
description: Git backed MCP
transport:
  type: stdio
  command: "${INSTALL_DIR}/run"
auth:
  type: none
install:
  type: git
  url: https://example.test/repo.git
  ref: main
  bootstrap:
    - "printf booted > booted.txt"
"#,
    );
    let system_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{system_path}", bin.display());
    let run_install = || {
        Command::new(env!("CARGO_BIN_EXE_hermes"))
            .arg("--state-dir")
            .arg(&state)
            .arg("--profile")
            .arg("coder")
            .args(["mcp", "install", "gitty"])
            .env("HERMES_OPTIONAL_MCPS", &catalog)
            .env("PATH", &path)
            .output()
            .unwrap()
    };

    let installed = run_install();
    assert!(installed.status.success(), "{}", stderr(&installed));
    let clone = std::fs::canonicalize(profile.join("mcp-installs").join("gitty")).unwrap();
    assert!(clone.join("cloned.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(clone.join("booted.txt")).unwrap(),
        "booted"
    );
    let stored = config(&profile);
    let entry = get_path(&stored, "mcp_servers.gitty").unwrap().unwrap();
    assert_eq!(
        entry["command"],
        serde_json::json!(clone.join("run").to_string_lossy())
    );
    let log = std::fs::read_to_string(&git_log).unwrap();
    assert!(log.contains("--depth\n1\n--branch\nmain"), "{log}");
    assert!(log.contains("https://example.test/repo.git"), "{log}");

    // Idempotent reinstall replaces the checkout (stale file disappears, bootstrap reruns).
    std::fs::write(clone.join("stale.txt"), "old").unwrap();
    let reinstalled = run_install();
    assert!(reinstalled.status.success(), "{}", stderr(&reinstalled));
    assert!(!clone.join("stale.txt").exists());
    assert!(clone.join("cloned.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(clone.join("booted.txt")).unwrap(),
        "booted"
    );
}

#[cfg(unix)]
#[test]
fn add_preset_fills_codex_transport_and_unknown_preset_fails() {
    use std::os::unix::fs::PermissionsExt;

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let catalog = temporary.path().join("optional-mcps");
    std::fs::create_dir_all(&catalog).unwrap();
    seed(&state, "model:\n  default: safe-model\n");
    let unknown = cli(
        &state,
        &catalog,
        &["mcp", "add", "x", "--preset", "missing"],
    );
    assert!(unknown.status.success());
    let text = format!("{}{}", stdout(&unknown), stderr(&unknown));
    assert!(text.contains("Unknown MCP preset: missing"), "{text}");

    let bin = temporary.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake_server =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
    let codex = bin.join("codex");
    std::fs::copy(&fake_server, &codex).unwrap();
    let mut permissions = std::fs::metadata(&codex).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&codex, permissions).unwrap();

    let path = std::env::var("PATH").unwrap_or_default();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .args(["mcp", "add", "codex-demo", "--preset", "codex"])
        .env("HERMES_OPTIONAL_MCPS", &catalog)
        .env("PATH", format!("{}:{path}", bin.display()))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let profile = state.join("profiles").join("coder");
    let stored = config(&profile);
    let entry = get_path(&stored, "mcp_servers.codex-demo")
        .unwrap()
        .unwrap();
    assert_eq!(entry["command"], "codex");
    assert_eq!(entry["args"], serde_json::json!(["mcp-server"]));
    assert_eq!(entry["enabled"], true);
    assert!(
        stdout(&output).contains("Saved 'codex-demo'"),
        "{}",
        stdout(&output)
    );
}
