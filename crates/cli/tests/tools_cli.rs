#![forbid(unsafe_code)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

fn cli_with_input(state: &Path, arguments: &[&str], input: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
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
    if let Some(input) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    } else {
        drop(child.stdin.take());
    }
    child.wait_with_output().unwrap()
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    cli_with_input(state, arguments, None)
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
        "# keep this comment\nmodel:\n  default: some-model\n",
    )
    .unwrap();
    profile
}

#[test]
fn list_shows_the_ported_toolsets_and_default_enablement() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Built-in toolsets (cli):"), "{text}");
    assert!(text.contains("\u{2713} enabled  todo"), "{text}");
    assert!(text.contains("\u{2713} enabled  clarify"), "{text}");
    assert!(text.contains("\u{2713} enabled  memory"), "{text}");
    assert!(text.contains("\u{2713} enabled  skills"), "{text}");
    assert!(text.contains("\u{2717} disabled  file"), "{text}");
    assert!(text.contains("\u{2717} disabled  terminal"), "{text}");
    assert!(text.contains("\u{2717} disabled  web"), "{text}");
}

#[test]
fn list_shows_configured_media_toolsets_enabled_by_default() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: some-model\nimage_gen:\n  provider: fal\ntts:\n  provider: openai\nauxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n",
    )
    .unwrap();
    let output = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("\u{2713} enabled  vision"), "{text}");
    assert!(text.contains("\u{2713} enabled  image_gen"), "{text}");
    assert!(text.contains("\u{2713} enabled  tts"), "{text}");
    assert!(
        text.contains("Creative image generation and editing"),
        "{text}"
    );
    assert!(text.contains("Video generation"), "{text}");
}

#[test]
fn disable_and_enable_write_the_platform_list_and_keep_comments() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let disable = cli(&state, &["tools", "disable", "memory", "--platform", "cli"]);
    assert!(disable.status.success(), "{}", stderr(&disable));
    assert!(stdout(&disable).contains("Disabled: memory"));
    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("# keep this comment"), "{text}");
    assert!(text.contains("platform_toolsets:"), "{text}");
    assert!(!text.contains("memory"), "{text}");

    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("\u{2717} disabled  memory"));

    let enable = cli(
        &state,
        &["tools", "enable", "web", "file", "--platform", "cli"],
    );
    assert!(enable.status.success(), "{}", stderr(&enable));
    assert!(stdout(&enable).contains("Enabled: web, file"));
    assert!(
        stdout(&enable).contains("does not offer web, file on cli from config"),
        "{}",
        stdout(&enable)
    );
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("\u{2713} enabled  web"));
    assert!(stdout(&list).contains("\u{2713} enabled  file"));
    assert!(stdout(&list).contains("(not offered from config by this port)"));

    let text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(text.contains("web"), "{text}");
    assert!(text.contains("file"), "{text}");
    assert!(text.contains("# keep this comment"), "{text}");
}

#[test]
fn explicit_platform_lists_are_respected() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    text.push_str("platform_toolsets:\n  api_server: [todo, file]\n");
    std::fs::write(profile.join("config.yaml"), text).unwrap();

    let list = cli(&state, &["tools", "list", "--platform", "api_server"]);
    assert!(stdout(&list).contains("\u{2713} enabled  todo"));
    assert!(stdout(&list).contains("\u{2713} enabled  file"));
    assert!(stdout(&list).contains("\u{2717} disabled  web"));
}

#[test]
fn platform_restrictions_and_disabled_toolsets_gate_list_and_enable() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    text.push_str(
        "platform_toolsets:\n  telegram: [discord, todo]\n  cli: [todo, memory]\nagent:\n  disabled_toolsets: [memory]\n",
    );
    std::fs::write(profile.join("config.yaml"), text).unwrap();

    // Restricted `discord` is dropped on telegram; disabled `memory` is not enabled on cli.
    let summary = cli(&state, &["tools", "--summary"]);
    assert!(summary.status.success(), "{}", stderr(&summary));
    let summary_text = stdout(&summary);
    assert!(summary_text.contains("telegram     todo"), "{summary_text}");
    let cli_line = summary_text
        .lines()
        .find(|line| line.trim_start().starts_with("cli "))
        .unwrap();
    assert!(!cli_line.contains("memory"), "{summary_text}");
    assert!(cli_line.contains("todo"), "{summary_text}");
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("\u{2717} disabled  memory"));
    assert!(stdout(&list).contains("\u{2713} enabled  todo"));

    // Enabling a globally suppressed toolset clears its suppression entry.
    let enable = cli(&state, &["tools", "enable", "memory", "--platform", "cli"]);
    assert!(enable.status.success(), "{}", stderr(&enable));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(
        !config.contains("disabled_toolsets:\n    - memory")
            && !config.contains("disabled_toolsets: [memory]"),
        "{config}"
    );
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("\u{2713} enabled  memory"));

    // Enable validate rejects a restricted toolset on another platform.
    let restricted = cli(&state, &["tools", "enable", "discord", "--platform", "cli"]);
    assert!(!restricted.status.success());
    assert!(
        stderr(&restricted).contains("not available on platform 'cli' (only: discord)"),
        "{}",
        stderr(&restricted)
    );
}

#[test]
fn post_setup_hooks_run_validated_keys_and_refuse_unknown_ones() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);

    let ddgs = cli(&state, &["tools", "post-setup", "ddgs"]);
    assert!(ddgs.status.success(), "{}", stderr(&ddgs));
    let text = stdout(&ddgs);
    assert!(text.contains("Running post-setup hook: ddgs"), "{text}");
    assert!(text.contains("built in"), "{text}");
    assert!(text.contains("Post-setup 'ddgs' complete"), "{text}");

    let chromium = cli(&state, &["tools", "post-setup", "chromium"]);
    assert!(chromium.status.success(), "{}", stderr(&chromium));
    let text = stdout(&chromium);
    assert!(
        text.contains("Chromium ready") || text.contains("Chromium is not installed"),
        "{text}"
    );

    let local_gap = cli(&state, &["tools", "post-setup", "kittentts"]);
    assert!(local_gap.status.success(), "{}", stderr(&local_gap));
    assert!(
        stdout(&local_gap).contains("not available in this port"),
        "{}",
        stdout(&local_gap)
    );

    let unknown = cli(&state, &["tools", "post-setup", "bogus"]);
    assert!(!unknown.status.success());
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        stderr(&unknown).contains("Unknown post-setup key: 'bogus'"),
        "{}",
        stderr(&unknown)
    );
}

#[test]
fn summary_and_bare_command_report_or_open_configuration() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);

    let summary = cli(&state, &["tools", "--summary"]);
    assert!(summary.status.success());
    assert!(stdout(&summary).contains("Hermes Tool Configuration"));
    assert!(stdout(&summary).contains("cli"));
    assert!(stdout(&summary).contains("api_server"));

    // Bare `hermes tools` opens the numbered UI; EOF is a clean no-op.
    let bare = cli_with_input(&state, &["tools"], Some(""));
    assert!(bare.status.success(), "{}", stderr(&bare));
    let text = stdout(&bare);
    assert!(text.contains("Hermes Tool Configuration"), "{text}");
    assert!(text.contains("Configure CLI"), "{text}");
    assert!(text.contains("Done"), "{text}");
    assert!(!text.contains("not ported yet"), "{text}");
}

#[test]
fn interactive_stdio_toggle_save_and_back_preserve_comments() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let config_path = profile.join("config.yaml");
    let before = std::fs::read_to_string(&config_path).unwrap();

    // Menu 1 = Configure CLI; 3 = file; b = back without saving; q = quit.
    let discarded = cli_with_input(&state, &["tools"], Some("1\n3\nb\nq\n"));
    assert!(discarded.status.success(), "{}", stderr(&discarded));
    assert_eq!(std::fs::read_to_string(&config_path).unwrap(), before);

    // Menu 1 = Configure CLI; 3 = file; s = save; 5 = Done.
    let saved = cli_with_input(&state, &["tools"], Some("1\n3\ns\n5\n"));
    assert!(saved.status.success(), "{}", stderr(&saved));
    let text = stdout(&saved);
    assert!(text.contains("Tools for CLI"), "{text}");
    assert!(text.contains("+ file"), "{text}");
    assert!(text.contains("Saved CLI configuration"), "{text}");
    let config = std::fs::read_to_string(&config_path).unwrap();
    assert!(config.contains("# keep this comment"), "{config}");
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("\u{2713} enabled  file"));
}

#[test]
fn interactive_stdio_enabling_web_configures_provider_env_and_hook() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_remove("FIRECRAWL_API_KEY")
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("coder")
        .arg("tools")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"1\n7\ns\n2\nfirecrawl-test-key\n5\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Web Search & Extract"), "{text}");
    assert!(text.contains("Saved FIRECRAWL_API_KEY"), "{text}");
    assert!(text.contains("Firecrawl configured!"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("backend: firecrawl"), "{config}");
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(
        env.contains("FIRECRAWL_API_KEY=firecrawl-test-key"),
        "{env}"
    );
}

#[test]
fn mcp_server_filters_show_in_list_and_server_tool_targets_toggle() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    text.push_str(
        "mcp_servers:\n  alpha:\n    command: alpha-server\n    tools:\n      include: [one, two]\n  beta:\n    url: https://beta.example/mcp\n    tools:\n      exclude: [bad]\n  gamma:\n    command: gamma-server\n",
    );
    std::fs::write(profile.join("config.yaml"), text).unwrap();

    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let text = stdout(&list);
    assert!(text.contains("MCP servers:"), "{text}");
    assert!(text.contains("alpha  [include only: one, two]"), "{text}");
    assert!(text.contains("beta  [excluded: bad]"), "{text}");
    assert!(text.contains("gamma  all tools enabled"), "{text}");

    let disable = cli(
        &state,
        &[
            "tools",
            "disable",
            "beta:other",
            "alpha:one",
            "--platform",
            "cli",
        ],
    );
    assert!(disable.status.success(), "{}", stderr(&disable));
    assert!(
        stdout(&disable).contains("Disabled: beta:other, alpha:one"),
        "{}",
        stdout(&disable)
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("# keep this comment"), "{config}");
    let parsed = hermes_config::document::parse_document(&config).unwrap();
    assert_eq!(
        hermes_config::document::get_path(&parsed, "mcp_servers.beta.tools.exclude").unwrap(),
        Some(&serde_json::json!(["bad", "other"]))
    );
    assert_eq!(
        hermes_config::document::get_path(&parsed, "mcp_servers.alpha.tools.exclude").unwrap(),
        Some(&serde_json::json!(["one"]))
    );

    let enable = cli(
        &state,
        &[
            "tools",
            "enable",
            "beta:bad",
            "beta:other",
            "--platform",
            "cli",
        ],
    );
    assert!(enable.status.success(), "{}", stderr(&enable));
    assert!(
        stdout(&enable).contains("Enabled: beta:bad, beta:other"),
        "{}",
        stdout(&enable)
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    let parsed = hermes_config::document::parse_document(&config).unwrap();
    assert_eq!(
        hermes_config::document::get_path(&parsed, "mcp_servers.beta.tools.exclude").unwrap(),
        Some(&serde_json::json!([]))
    );
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(stdout(&list).contains("beta  all tools enabled"));

    let unknown = cli(&state, &["tools", "disable", "bogus:tool"]);
    assert!(!unknown.status.success());
    assert!(
        stderr(&unknown).contains("MCP server 'bogus' not found in config"),
        "{}",
        stderr(&unknown)
    );
    let invalid = cli(&state, &["tools", "disable", "alpha:"]);
    assert!(!invalid.status.success());
    assert!(stderr(&invalid).contains("Invalid MCP target 'alpha:'"));

    let noop = cli(&state, &["tools", "enable", "beta:missing"]);
    assert!(noop.status.success());
    assert!(
        stdout(&noop).contains("Nothing changed: beta:missing already enabled for cli."),
        "{}",
        stdout(&noop)
    );
}

#[test]
fn list_warns_about_partially_stripped_toolsets_and_enable_restores() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let mut text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    text.push_str(
        "platform_toolsets:\n  cli: [web, todo]\nagent:\n  disabled_toolsets: [search]\n",
    );
    std::fs::write(profile.join("config.yaml"), text).unwrap();

    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let text = stdout(&list);
    assert!(
        text.contains(
            "web_search removed by agent.disabled_toolsets: search (run `hermes tools enable web` to restore)"
        ),
        "{text}"
    );

    let restored = cli(&state, &["tools", "enable", "web", "--platform", "cli"]);
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert!(stdout(&restored).contains("Enabled: web"));
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    let parsed = hermes_config::document::parse_document(&config).unwrap();
    assert_eq!(
        hermes_config::document::get_path(&parsed, "agent.disabled_toolsets").unwrap(),
        Some(&serde_json::json!([]))
    );
    let list = cli(&state, &["tools", "list", "--platform", "cli"]);
    assert!(!stdout(&list).contains("removed by agent.disabled_toolsets"));
}

#[test]
fn interactive_stdio_mcp_menu_probes_and_reports_connection_failures() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let config_text = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!("{config_text}mcp_servers:\n  ghost:\n    command: definitely-not-a-real-mcp-binary-xyz\n"),
    )
    .unwrap();
    // Menu: 1 CLI, 2 API Server, 3 Global, 4 Reconfigure, 5 shared metrics,
    // 6 Configure MCP server tools, 7 Done.
    let output = cli_with_input(&state, &["tools"], Some("6\n7\n"));
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Configure MCP server tools"), "{text}");
    assert!(
        text.contains("Discovering tools from MCP servers..."),
        "{text}"
    );
    assert!(text.contains("Could not connect to 'ghost'"), "{text}");
    assert!(
        text.contains("Could not discover tools from any MCP server."),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
        format!(
            "{config_text}mcp_servers:\n  ghost:\n    command: definitely-not-a-real-mcp-binary-xyz\n"
        )
    );
}

#[test]
fn interactive_stdio_shared_metrics_menu_row_saves_telemetry_consent() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    // 1 CLI, 2 API Server, 3 Global, 4 Reconfigure, 5 shared metrics, 6 Done.
    let output = cli_with_input(&state, &["tools"], Some("5\ny\n6\n"));
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Configure shared metrics  (off)"), "{text}");
    assert!(
        text.contains("Configure shared metrics  (sending to Nous)"),
        "{text}"
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("# keep this comment"), "{config}");
    let parsed = hermes_config::document::parse_document(&config).unwrap();
    assert_eq!(
        hermes_config::document::get_path(&parsed, "telemetry.shared_metrics.enabled").unwrap(),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        hermes_config::document::get_path(&parsed, "telemetry.shared_metrics.send").unwrap(),
        Some(&serde_json::json!(true))
    );
}
