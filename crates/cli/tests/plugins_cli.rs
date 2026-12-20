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
        .arg("plugins")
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
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo-plugin\n  disabled:\n    - web/exa\n",
    )
    .unwrap();
    profile
}

fn seed_plugins(profile: &Path) {
    std::fs::create_dir_all(profile.join("plugins/demo")).unwrap();
    std::fs::write(
        profile.join("plugins/demo/plugin.yaml"),
        "name: demo-plugin\nversion: 1.2.0\ndescription: Demo plugin\nemits:\n  - before_turn\nlistens:\n  - after_turn\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins/web/exa")).unwrap();
    std::fs::write(
        profile.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\ndescription: Exa search\nemits:\n  - web_search\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins/portable")).unwrap();
    std::fs::write(
        profile.join("plugins/portable/plugin.json"),
        "{\"name\":\"portable-plugin\",\"version\":\"0.1\",\"description\":\"Portable package\"}\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugins/empty")).unwrap();
    std::fs::create_dir_all(profile.join("plugins/memory")).unwrap();
    std::fs::write(
        profile.join("plugins/memory/plugin.yaml"),
        "name: memory-plugin\n",
    )
    .unwrap();
}

#[test]
fn plugins_list_reports_status_version_and_source() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);

    let output = cli(&state, &["list", "--plain"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("enabled      user     1.2.0    demo-plugin"),
        "{text}"
    );
    assert!(
        text.contains("disabled     user     2.0.0    exa"),
        "{text}"
    );
    assert!(
        text.contains("not enabled  user     0.1      portable-plugin"),
        "{text}"
    );
    assert!(!text.contains("memory-plugin"), "{text}");
    assert!(!text.contains("empty"), "{text}");

    let json = cli(&state, &["list", "--json"]);
    assert!(json.status.success(), "{}", stderr(&json));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    let statuses = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_owned(),
                row["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert!(statuses.contains(&("demo-plugin".to_owned(), "enabled".to_owned())));
    assert!(statuses.contains(&("exa".to_owned(), "disabled".to_owned())));
    assert!(statuses.contains(&("portable-plugin".to_owned(), "not enabled".to_owned())));

    let enabled = cli(&state, &["list", "--enabled", "--plain"]);
    assert!(enabled.status.success(), "{}", stderr(&enabled));
    let text = stdout(&enabled);
    assert!(text.contains("demo-plugin"), "{text}");
    assert!(!text.contains("exa"), "{text}");
}

#[test]
fn plugins_show_reports_key_emits_and_settings() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);
    std::fs::write(
        profile.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\ndescription: Exa search\nemits:\n  - web_search\nlistens:\n  - before_turn\nconfig_schema:\n  api_key:\n    type: secret\n    env: EXA_KEY\n  timeout:\n    type: integer\n    label: Timeout seconds\n",
    )
    .unwrap();

    let output = cli(&state, &["show", "exa"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Status: disabled"), "{text}");
    assert!(text.contains("Source: user"), "{text}");
    assert!(text.contains("Key: web/exa"), "{text}");
    assert!(text.contains("Emits: web_search"), "{text}");
    assert!(text.contains("Listens: before_turn"), "{text}");
    assert!(text.contains("Settings: 2"), "{text}");

    let missing = cli(&state, &["show", "ghost"]);
    assert!(!missing.status.success());
    assert!(
        stdout(&missing).contains("Plugin 'ghost' not found"),
        "{}",
        stdout(&missing)
    );
}

#[test]
fn plugins_enable_and_disable_update_the_selection() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);

    let enable = cli(&state, &["enable", "exa"]);
    assert!(enable.status.success(), "{}", stderr(&enable));
    assert!(
        stdout(&enable).contains("\u{2713} Plugin web/exa enabled."),
        "{}",
        stdout(&enable)
    );
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        config["plugins"]["enabled"],
        serde_json::json!(["demo-plugin", "web/exa"])
    );
    assert_eq!(config["plugins"]["disabled"], serde_json::json!([]));

    let disable = cli(&state, &["disable", "demo-plugin"]);
    assert!(disable.status.success(), "{}", stderr(&disable));
    assert!(
        stdout(&disable).contains("\u{2298} Plugin demo-plugin disabled."),
        "{}",
        stdout(&disable)
    );
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["enabled"], serde_json::json!(["web/exa"]));
    assert_eq!(
        config["plugins"]["disabled"],
        serde_json::json!(["demo-plugin"])
    );

    let again = cli(&state, &["enable", "exa"]);
    assert!(again.status.success());
    assert!(
        stdout(&again).contains("Plugin 'web/exa' is already enabled."),
        "{}",
        stdout(&again)
    );
    let again = cli(&state, &["disable", "demo-plugin"]);
    assert!(again.status.success());
    assert!(
        stdout(&again).contains("Plugin 'demo-plugin' is already disabled."),
        "{}",
        stdout(&again)
    );

    let missing = cli(&state, &["enable", "ghost"]);
    assert!(!missing.status.success());
    assert!(
        stdout(&missing).contains("No plugin named 'ghost'"),
        "{}",
        stdout(&missing)
    );
}

#[test]
fn plugins_config_prints_declared_settings_without_a_terminal() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);
    std::fs::write(
        profile.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\ndescription: Exa search\nrequires_env:\n  - EXA_KEY\n  - name: EXA_REGION\n    description: Region for search\nconfig_schema:\n  timeout:\n    type: integer\n    label: Timeout seconds\n    description: Request timeout\n    default: 30\n  mode:\n    type: string\n    choices:\n      - fast\n      - slow\n    label: Mode\n  api_key:\n    type: secret\n    label: API key\n    env: EXA_KEY\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo-plugin\n  entries:\n    web/exa:\n      settings:\n        timeout: 45\n        mode: fast\n",
    )
    .unwrap();
    std::fs::write(profile.join(".env"), "EXA_KEY=secret-value\n").unwrap();

    let output = cli(&state, &["config", "exa"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("exa settings:"), "{text}");
    assert!(text.contains("Timeout seconds: 45"), "{text}");
    assert!(
        text.contains("plugins.entries.web/exa.settings.timeout \u{2014} Request timeout"),
        "{text}"
    );
    assert!(text.contains("Mode: fast"), "{text}");
    assert!(text.contains("API key: set"), "{text}");
    assert!(text.contains(".env EXA_KEY"), "{text}");
    assert!(text.contains("EXA_REGION: not set"), "{text}");
    assert!(
        text.contains("Run `hermes plugins config exa` in a terminal to change them."),
        "{text}"
    );

    let empty = cli(&state, &["config", "demo-plugin"]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert!(
        stdout(&empty).contains("demo-plugin has no settings to configure."),
        "{}",
        stdout(&empty)
    );
}

#[test]
fn plugins_capabilities_report_declared_grants_and_legacy_keys() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);
    std::fs::write(
        profile.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\ndescription: Exa search\ncapabilities:\n  - tools.override\n  - llm.provider_override\n  - llm.side_question\n  - unknown.capability\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo-plugin\n  entries:\n    web/exa:\n      granted_capabilities:\n        - llm.provider_override\n        - gateway.platform_actions\n      allow_tool_override: true\n",
    )
    .unwrap();

    let output = cli(&state, &["capabilities"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("web/exa (user)"), "{text}");
    assert!(
        text.contains("tools.override: granted (via legacy allow_* key"),
        "{text}"
    );
    assert!(text.contains("llm.provider_override: granted"), "{text}");
    assert!(text.contains("llm.side_question: not granted"), "{text}");
    assert!(
        text.contains("gateway.platform_actions: granted (not declared in manifest)"),
        "{text}"
    );
    assert!(!text.contains("unknown.capability"), "{text}");
    assert!(!text.contains("demo-plugin"), "{text}");

    let one = cli(&state, &["capabilities", "exa"]);
    assert!(one.status.success(), "{}", stderr(&one));
    assert!(stdout(&one).contains("web/exa (user)"), "{}", stdout(&one));

    let none = cli(&state, &["capabilities", "demo-plugin"]);
    assert!(none.status.success(), "{}", stderr(&none));
    let text = stdout(&none);
    assert!(text.contains("demo-plugin (user)"), "{text}");
    assert!(text.contains("declared: (none)"), "{text}");

    let missing = cli(&state, &["capabilities", "ghost"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("Plugin 'ghost' not found"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn plugins_auto_update_shows_and_sets_the_flag() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo-plugin\n  auto_update_check_hours: 6.5\n",
    )
    .unwrap();
    let marker = profile.join("plugin-update-checks/last-run");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "2026-12-01\n").unwrap();

    let show = cli(&state, &["auto-update"]);
    assert!(show.status.success(), "{}", stderr(&show));
    assert!(
        stdout(&show).contains(
            "Plugin auto-update: off (gateway check every 6.5h; updates load in new sessions)"
        ),
        "{}",
        stdout(&show)
    );

    let on = cli(&state, &["auto-update", "on"]);
    assert!(on.status.success(), "{}", stderr(&on));
    assert!(
        stdout(&on).contains(
            "Plugin auto-update: on (gateway check every 6.5h; updates load in new sessions)"
        ),
        "{}",
        stdout(&on)
    );
    assert!(!marker.exists());
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["auto_apply"], true);

    let off = cli(&state, &["auto-update", "off"]);
    assert!(off.status.success(), "{}", stderr(&off));
    assert!(
        stdout(&off).contains("Plugin auto-update: off"),
        "{}",
        stdout(&off)
    );
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["auto_apply"], false);

    let default_state = temp.path().join("default");
    let default_profile = seed(&default_state);
    std::fs::write(
        default_profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\n",
    )
    .unwrap();
    let default = cli(&default_state, &["auto-update"]);
    assert!(default.status.success(), "{}", stderr(&default));
    assert!(
        stdout(&default).contains("gateway check every 24h"),
        "{}",
        stdout(&default)
    );
}

#[test]
fn plugins_remove_deletes_the_tree_and_clears_the_selection() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    seed_plugins(&profile);
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo-plugin\n  disabled:\n    - web/exa\n  entries:\n    web/exa:\n      settings:\n        timeout: 45\n",
    )
    .unwrap();

    let output = cli(&state, &["remove", "demo-plugin"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("\u{2717} Plugin demo-plugin removed from"),
        "{}",
        stdout(&output)
    );
    assert!(!profile.join("plugins/demo").exists());
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["enabled"], serde_json::json!([]));
    assert_eq!(
        config["plugins"]["disabled"],
        serde_json::json!(["web/exa"])
    );

    let nested = cli(&state, &["rm", "exa"]);
    assert!(nested.status.success(), "{}", stderr(&nested));
    assert!(!profile.join("plugins/web/exa").exists());
    assert!(profile.join("plugins/web").is_dir());
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(config["plugins"]["entries"].get("web/exa").is_none());
    assert_eq!(config["plugins"]["disabled"], serde_json::json!([]));

    let missing = cli(&state, &["uninstall", "ghost"]);
    assert!(!missing.status.success());
    assert!(
        stdout(&missing).contains("No plugin named 'ghost'"),
        "{}",
        stdout(&missing)
    );

    let external = temp.path().join("external");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(external.join("plugin.yaml"), "name: linked\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external, profile.join("plugins/linked")).unwrap();
    #[cfg(unix)]
    {
        let linked = cli(&state, &["remove", "linked"]);
        assert!(linked.status.success(), "{}", stderr(&linked));
        assert!(!profile.join("plugins/linked").exists());
        assert!(external.join("plugin.yaml").exists());
    }
}

#[test]
fn plugins_idle_tasks_list_pause_and_resume() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let tasks = profile.join("plugin-data/demo/idle-tasks");
    std::fs::create_dir_all(&tasks).unwrap();
    std::fs::write(
        tasks.join("curate.json"),
        "{\"plugin\":\"demo\",\"task\":\"curate\",\"last_run_at\":\"2026-12-01T00:00:00+00:00\",\"run_count\":3,\"paused\":false,\"last_status\":\"ok\",\"last_summary\":\"done\",\"interval_hours\":24}\n",
    )
    .unwrap();
    std::fs::create_dir_all(profile.join("plugin-data/other/idle-tasks")).unwrap();
    std::fs::write(
        profile.join("plugin-data/other/idle-tasks/sync.json"),
        "{\"plugin\":\"other\",\"task\":\"sync\",\"run_count\":0,\"paused\":false,\"interval_hours\":6}\n",
    )
    .unwrap();

    let output = cli(&state, &["idle-tasks"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(
            "demo:curate  ok  runs=3  last=2026-12-01T00:00:00+00:00  next=2026-12-02T00:00:00+00:00"
        ),
        "{text}"
    );
    assert!(text.contains("    done"), "{text}");
    assert!(
        text.contains("other:sync  seeded  runs=0  last=-  next=-"),
        "{text}"
    );

    let filtered = cli(&state, &["idle-tasks", "demo"]);
    assert!(filtered.status.success(), "{}", stderr(&filtered));
    let text = stdout(&filtered);
    assert!(text.contains("demo:curate"), "{text}");
    assert!(!text.contains("other:sync"), "{text}");

    let pause = cli(&state, &["idle-tasks", "demo", "--pause", "curate"]);
    assert!(pause.status.success(), "{}", stderr(&pause));
    assert!(
        stdout(&pause).contains("demo:curate paused"),
        "{}",
        stdout(&pause)
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tasks.join("curate.json")).unwrap()).unwrap();
    assert_eq!(stored["paused"], true);
    let paused = cli(&state, &["idle-tasks"]);
    assert!(paused.status.success());
    assert!(
        stdout(&paused).contains("demo:curate  paused"),
        "{}",
        stdout(&paused)
    );

    let resume = cli(&state, &["idle-tasks", "demo", "--resume", "curate"]);
    assert!(resume.status.success(), "{}", stderr(&resume));
    assert!(
        stdout(&resume).contains("demo:curate resumed"),
        "{}",
        stdout(&resume)
    );
    let stored: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(tasks.join("curate.json")).unwrap()).unwrap();
    assert_eq!(stored["paused"], false);

    let missing = cli(&state, &["idle-tasks", "demo", "--pause", "ghost"]);
    assert!(!missing.status.success());
    assert!(
        stderr(&missing).contains("No idle task 'ghost' of plugin 'demo'"),
        "{}",
        stderr(&missing)
    );

    let empty_state = temp.path().join("empty");
    let empty_profile = seed(&empty_state);
    std::fs::create_dir_all(empty_profile.join("plugin-data")).unwrap();
    let empty = cli(&empty_state, &["idle-tasks"]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert!(
        stdout(&empty).contains("No plugin idle tasks have been seeded in this profile."),
        "{}",
        stdout(&empty)
    );
}

#[test]
fn plugins_validate_reports_manifest_checks() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let valid = temp.path().join("valid");
    std::fs::create_dir_all(&valid).unwrap();
    std::fs::write(
        valid.join("plugin.yaml"),
        "name: demo\nversion: 1.0.0\ndescription: Demo plugin\nrequires_hermes: \">=0.19\"\nconfig_schema:\n  timeout:\n    type: integer\n    required: true\nrequires_env:\n  - DEMO_KEY\n  - name: DEMO_REGION\ncapabilities:\n  - tools.override\n",
    )
    .unwrap();
    std::fs::write(valid.join("__init__.py"), "").unwrap();

    let output = cli(&state, &["validate", valid.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("\u{2713} manifest"), "{text}");
    assert!(
        text.contains("name, version, description present"),
        "{text}"
    );
    assert!(text.contains("\u{2713} config schema"), "{text}");
    assert!(text.contains("\u{2713} requires_env"), "{text}");
    assert!(text.contains("\u{2713} capabilities"), "{text}");
    assert!(text.contains("Validation passed."), "{text}");

    let json = cli(&state, &["validate", valid.to_str().unwrap(), "--json"]);
    assert!(json.status.success(), "{}", stderr(&json));
    let report: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(report["ok"], true);
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|check| check["name"] == "loadable")
    );

    let invalid = temp.path().join("invalid");
    std::fs::create_dir_all(&invalid).unwrap();
    std::fs::write(
        invalid.join("plugin.yaml"),
        "name: broken\nversion: 1\nconfig_schema:\n  bad:\n    type: nope\nrequires_env:\n  - lowercase\ncapabilities:\n  - ghost.cap\n",
    )
    .unwrap();
    let output = cli(&state, &["validate", invalid.to_str().unwrap()]);
    assert!(!output.status.success());
    let text = stdout(&output);
    assert!(
        text.contains("missing required field(s): description"),
        "{text}"
    );
    assert!(text.contains("unknown type 'nope'"), "{text}");
    assert!(text.contains("not UPPER_SNAKE_CASE"), "{text}");
    assert!(text.contains("unknown capability 'ghost.cap'"), "{text}");
    assert!(text.contains("nothing to load"), "{text}");
    assert!(text.contains("Validation failed."), "{text}");

    let missing = temp.path().join("missing");
    std::fs::create_dir_all(&missing).unwrap();
    let output = cli(&state, &["validate", missing.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("no plugin.yaml (or portable plugin.json)"),
        "{}",
        stdout(&output)
    );

    let not_dir = temp.path().join("not-a-dir");
    std::fs::write(&not_dir, "x").unwrap();
    let output = cli(&state, &["validate", not_dir.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stdout(&output).contains("is not a directory"),
        "{}",
        stdout(&output)
    );
}

fn git_plugin(dir: &std::path::Path, name: &str, remote: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("plugin.yaml"),
        format!("name: {name}\nversion: 1.0.0\ndescription: Demo\n"),
    )
    .unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "bot@example.invalid"],
        vec!["config", "user.name", "Bot"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "init"],
        vec!["remote", "add", "origin", remote],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }
}

#[test]
fn plugins_pack_export_pins_git_plugins_and_warns_on_local_ones() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    git_plugin(
        &profile.join("plugins/demo"),
        "demo",
        "git@github.com:owner/demo.git",
    );
    git_plugin(
        &profile.join("plugins/other"),
        "other",
        "https://github.com/owner/other.git",
    );
    std::fs::create_dir_all(profile.join("plugins/local")).unwrap();
    std::fs::write(
        profile.join("plugins/local/plugin.yaml"),
        "name: local\nversion: 1.0.0\ndescription: Local only\n",
    )
    .unwrap();

    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\nplugins:\n  enabled:\n    - demo\n    - local\n",
    )
    .unwrap();
    let output = cli(
        &state,
        &["pack", "export", "--enabled-only", "--name", "team-pack"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("# WARNING (not exported): local:"), "{text}");
    assert!(text.contains("name: team-pack"), "{text}");
    assert!(text.contains("repo: owner/demo"), "{text}");
    assert!(!text.contains("owner/other"), "{text}");

    let yaml = text
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    let doc = hermes_config::document::parse_document(&yaml).unwrap();
    let plugins = doc["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 1, "{yaml}");
    assert_eq!(plugins[0]["repo"], "owner/demo");
    assert!(matches!(plugins[0]["ref"].as_str().unwrap().len(), 40 | 64));

    let all = cli(&state, &["pack", "export"]);
    assert!(all.status.success(), "{}", stderr(&all));
    let text = stdout(&all);
    assert!(text.contains("owner/demo"), "{text}");
    assert!(text.contains("owner/other"), "{text}");
    assert!(text.contains("# WARNING (not exported): local:"), "{text}");
}

#[test]
fn plugins_pack_show_reviews_a_pack_and_rejects_invalid_entries() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let pack = temp.path().join("hermes-pack.yaml");
    std::fs::write(
        &pack,
        format!(
            "name: team-pack\nversion: 1.0.0\nauthor: Team\ndescription: Shared set\nplugins:\n  - repo: owner/demo\n    ref: {sha}\n  - name: catalog-thing\n    ref: {sha}\nconfig:\n  demo:\n    timeout: 30\nskills:\n  - skill-one\n"
        ),
    )
    .unwrap();

    let output = cli(&state, &["pack", "show", pack.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("team-pack v1.0.0 \u{2014} by Team"), "{text}");
    assert!(text.contains("Shared set"), "{text}");
    assert!(text.contains("owner/demo"), "{text}");
    assert!(text.contains("0123456789ab"), "{text}");
    assert!(
        text.contains("unresolved: not found in the plugin catalog"),
        "{text}"
    );
    assert!(text.contains("demo.timeout = 30"), "{text}");
    assert!(text.contains("skill-one"), "{text}");
    assert!(
        text.contains("third-party code \u{00d7} 2 plugins"),
        "{text}"
    );

    let missing = temp.path().join("missing-name.yaml");
    std::fs::write(
        &missing,
        format!("plugins:\n  - repo: owner/demo\n    ref: {sha}\n"),
    )
    .unwrap();
    let output = cli(&state, &["pack", "show", missing.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("missing a 'name'"),
        "{}",
        stderr(&output)
    );

    let bad_ref = temp.path().join("bad-ref.yaml");
    std::fs::write(
        &bad_ref,
        "name: bad\nplugins:\n  - repo: owner/demo\n    ref: main\n",
    )
    .unwrap();
    let output = cli(&state, &["pack", "show", bad_ref.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("exact 40-character commit SHAs"),
        "{}",
        stderr(&output)
    );

    let secret = temp.path().join("secret.yaml");
    std::fs::write(
        &secret,
        format!("name: secret\nplugins:\n  - repo: owner/demo\n    ref: {sha}\nconfig:\n  demo:\n    api_key: nope\n"),
    )
    .unwrap();
    let output = cli(&state, &["pack", "show", secret.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("secret-shaped key"),
        "{}",
        stderr(&output)
    );

    let reserved = temp.path().join("reserved.yaml");
    std::fs::write(
        &reserved,
        format!("name: reserved\nplugins:\n  - repo: owner/demo\n    ref: {sha}\nconfig:\n  demo:\n    granted_capabilities:\n      - tools.override\n"),
    )
    .unwrap();
    let output = cli(&state, &["pack", "show", reserved.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("reserved key"),
        "{}",
        stderr(&output)
    );

    let empty = temp.path().join("empty.yaml");
    std::fs::write(&empty, "name: empty\nplugins: []\n").unwrap();
    let output = cli(&state, &["pack", "show", empty.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("non-empty 'plugins' list"),
        "{}",
        stderr(&output)
    );

    let missing_file = temp.path().join("nope.yaml");
    let output = cli(&state, &["pack", "show", missing_file.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("Pack file not found"),
        "{}",
        stderr(&output)
    );
}
