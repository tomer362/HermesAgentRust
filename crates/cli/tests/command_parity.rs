#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, profile: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env_remove("HERMES_YOLO_MODE")
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments)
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
fn mcp_and_plugins_alias_surfaces_resolve() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "{}\n");
    std::fs::create_dir_all(profile.join("plugins/demo")).unwrap();
    std::fs::write(
        profile.join("plugins/demo/plugin.yaml"),
        "name: demo-plugin\nversion: 1.2.0\ndescription: Demo plugin\nconfig_schema:\n  api_key:\n    type: secret\n",
    )
    .unwrap();

    let mcp_help = cli(&state, "coder", &["mcp", "--help"]);
    assert!(mcp_help.status.success());
    assert!(
        stdout(&mcp_help).contains("config"),
        "{}",
        stdout(&mcp_help)
    );
    let mcp_config = cli(&state, "coder", &["mcp", "config", "ghost"]);
    assert!(mcp_config.status.success(), "{}", stderr(&mcp_config));
    assert!(
        stdout(&mcp_config).contains("not found in config"),
        "{}",
        stdout(&mcp_config)
    );

    for arguments in [
        vec!["plugins", "ls", "--plain"],
        vec!["plugins", "info", "demo-plugin"],
        vec!["plugins", "settings", "demo-plugin"],
        vec!["plugins", "configure", "demo-plugin"],
    ] {
        let output = cli(&state, "coder", &arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).contains("demo-plugin") || stdout(&output).contains("demo"),
            "{arguments:?}: {}",
            stdout(&output)
        );
    }
    let plugins_help = cli(&state, "coder", &["plugins", "--help"]);
    let help = stdout(&plugins_help);
    for needle in ["ls", "info", "configure", "settings", "check", "autoupdate"] {
        assert!(help.contains(needle), "{needle} missing from {help}");
    }
    let check = cli(&state, "coder", &["plugins", "check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(
        stdout(&check).contains("Plugin updates"),
        "{}",
        stdout(&check)
    );
    let check_updates = cli(&state, "coder", &["plugins", "check-updates", "--json"]);
    assert!(check_updates.status.success(), "{}", stderr(&check_updates));
    let rows: Value = serde_json::from_str(&stdout(&check_updates)).unwrap();
    assert_eq!(rows[0]["name"], "demo");
    assert_eq!(rows[0]["class"], "manual");
}

#[test]
fn peer_add_list_set_remove_aliases_and_remote_parity() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "{}\n");

    let add = cli(
        &state,
        "coder",
        &[
            "peer",
            "add",
            "spark",
            "--url",
            "http://spark.lan:8377/",
            "--key",
            "s3cret",
            "--note",
            "homelab",
        ],
    );
    assert!(add.status.success(), "{}", stderr(&add));
    let text = stdout(&add);
    assert!(
        text.contains("Peer 'spark' saved (http://spark.lan:8377)"),
        "{text}"
    );
    assert!(text.contains("HERMES_PEER_SPARK_KEY"), "{text}");
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["bot_peers"]["spark"]["url"], "http://spark.lan:8377");
    assert_eq!(config["bot_peers"]["spark"]["note"], "homelab");
    let env = std::fs::read_to_string(profile.join(".env")).unwrap();
    assert!(env.contains("HERMES_PEER_SPARK_KEY=s3cret"), "{env}");

    let listed = cli(&state, "coder", &["peer", "ls"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert!(
        stdout(&listed).contains("spark\thttp://spark.lan:8377\t[key set] — homelab"),
        "{}",
        stdout(&listed)
    );

    let set = cli(
        &state,
        "coder",
        &[
            "peer",
            "set",
            "spark",
            "--url",
            "https://spark.example:8443",
        ],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(stdout(&set).contains("No key given"), "{}", stdout(&set));
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        config["bot_peers"]["spark"]["url"],
        "https://spark.example:8443"
    );

    let bad_name = cli(
        &state,
        "coder",
        &["peer", "add", "Bad Name", "--url", "http://host:1"],
    );
    assert!(!bad_name.status.success());
    assert!(
        stderr(&bad_name).contains("Invalid peer name"),
        "{}",
        stderr(&bad_name)
    );
    let bad_url = cli(
        &state,
        "coder",
        &["peer", "add", "host", "--url", "ftp://host"],
    );
    assert!(!bad_url.status.success());
    assert!(
        stderr(&bad_url).contains("must be an http(s) gateway base URL"),
        "{}",
        stderr(&bad_url)
    );
    let remote = cli(&state, "coder", &["peer", "dm", "missing", "hello"]);
    assert!(!remote.status.success());
    assert!(
        stderr(&remote).contains("No peer named 'missing'"),
        "{}",
        stderr(&remote)
    );

    let removed = cli(&state, "coder", &["peer", "rm", "spark"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(
        stdout(&removed).contains("Peer 'spark' removed"),
        "{}",
        stdout(&removed)
    );
    let listed = cli(&state, "coder", &["peer", "list"]);
    assert!(
        stdout(&listed).contains("No peers registered"),
        "{}",
        stdout(&listed)
    );
}

#[test]
fn connectors_browser_and_acp_fail_with_explicit_parity_errors() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");

    let connectors = cli(&state, "coder", &["connectors", "ls"]);
    assert!(!connectors.status.success());
    assert!(
        stderr(&connectors).contains("connectors list is not supported by this port yet"),
        "{}",
        stderr(&connectors)
    );
    let connectors_help = cli(&state, "coder", &["connectors", "--help"]);
    for needle in ["ls", "accounts", "connect", "rename", "disconnect"] {
        assert!(
            stdout(&connectors_help).contains(needle),
            "{needle} missing from {}",
            stdout(&connectors_help)
        );
    }

    let browser_help = cli(&state, "coder", &["browser", "--help"]);
    for needle in ["close-profile", "export-signins"] {
        assert!(
            stdout(&browser_help).contains(needle),
            "{needle} missing from {}",
            stdout(&browser_help)
        );
    }
    let bare_browser = cli(&state, "coder", &["browser"]);
    assert!(!bare_browser.status.success());
    assert!(
        stderr(&bare_browser).contains("requires a subcommand"),
        "{}",
        stderr(&bare_browser)
    );
    let export_signins = cli(&state, "coder", &["browser", "export-signins"]);
    assert_eq!(export_signins.status.code(), Some(2));
    assert!(
        stderr(&export_signins).contains("export-signins"),
        "{}",
        stderr(&export_signins)
    );

    let version = cli(&state, "coder", &["acp", "--version"]);
    assert!(version.status.success(), "{}", stderr(&version));
    assert!(stdout(&version).contains(env!("CARGO_PKG_VERSION")));
    let check = cli(&state, "coder", &["acp", "--check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    assert!(stdout(&check).contains("Hermes ACP check OK"));
    let setup = cli(&state, "coder", &["acp", "--setup"]);
    assert!(setup.status.success(), "{}", stderr(&setup));
    assert!(stdout(&setup).contains("hermes model"));
    let setup_browser = cli(&state, "coder", &["acp", "--setup-browser"]);
    assert!(!setup_browser.status.success());
    assert!(
        stderr(&setup_browser).contains("not supported by this port yet"),
        "{}",
        stderr(&setup_browser)
    );
}

#[test]
fn browse_and_sessions_browse_report_empty_store_and_flags() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    for arguments in [
        vec!["browse"],
        vec!["browse", "--limit", "5", "--all"],
        vec!["sessions", "browse", "--source", "cli"],
    ] {
        let output = cli(&state, "coder", &arguments);
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).contains("No sessions found."),
            "{arguments:?}: {}",
            stdout(&output)
        );
    }
    let help = cli(&state, "coder", &["browse", "--help"]);
    let text = stdout(&help);
    for needle in ["source", "limit", "all"] {
        assert!(text.contains(needle), "{needle} missing from {text}");
    }
}

fn git(repo: &Path, arguments: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(arguments)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap()
}

#[test]
fn worktree_list_ls_and_audit_report_git_worktrees() {
    if Command::new("git")
        .arg("--version")
        .output()
        .map_or(true, |output| !output.status.success())
    {
        return;
    }
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let repo = temporary.path().join("project");
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&repo, &["init"]).status.success());
    assert!(
        git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"])
            .status
            .success()
    );
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    assert!(git(&repo, &["add", "a.txt"]).status.success());
    assert!(git(&repo, &["commit", "-m", "init"]).status.success());
    let repo_arg = repo.to_string_lossy().into_owned();
    let added = git(
        &repo,
        &["worktree", "add", "-b", "hermes/clean", ".worktrees/clean"],
    );
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );

    let listed = cli(
        &state,
        "coder",
        &["worktree", "list", "--repo", &repo_arg, "--json"],
    );
    assert!(listed.status.success(), "{}", stderr(&listed));
    let payload: Value = serde_json::from_str(&stdout(&listed)).unwrap();
    assert!(
        payload["repo"].as_str().unwrap().ends_with("project"),
        "{payload}"
    );
    let trees = payload["trees"].as_array().unwrap();
    assert_eq!(trees.len(), 1, "{payload}");
    assert_eq!(trees[0]["name"], "clean");
    assert_eq!(trees[0]["branch"], "hermes/clean");
    assert_eq!(trees[0]["verdict"], "reap");
    assert!(trees[0]["age_days"].is_number());
    assert!(trees[0].get("size_mb").is_some());
    assert!(trees[0]["untracked"].is_array());
    assert!(payload["external_trees"].is_array());
    assert!(payload["branches"].is_array());
    assert_eq!(payload["archives"], serde_json::json!([]));

    let alias = cli(
        &state,
        "coder",
        &["worktree", "ls", "--repo", &repo_arg, "--json"],
    );
    assert!(alias.status.success(), "{}", stderr(&alias));
    let alias_payload: Value = serde_json::from_str(&stdout(&alias)).unwrap();
    assert_eq!(alias_payload["repo"], payload["repo"]);
    assert_eq!(alias_payload["trees"][0]["name"], "clean");
    assert_eq!(alias_payload["trees"][0]["verdict"], "reap");
    assert_eq!(alias_payload["branches"], payload["branches"]);
    assert_eq!(alias_payload["external_trees"], payload["external_trees"]);
    let audit = cli(&state, "coder", &["worktree", "audit", "--repo", &repo_arg]);
    assert!(audit.status.success(), "{}", stderr(&audit));
    let text = stdout(&audit);
    assert!(text.contains("TREE") && text.contains("clean"), "{text}");
    assert!(text.contains("reap"), "{text}");

    let prune = cli(&state, "coder", &["worktree", "prune", "--repo", &repo_arg]);
    assert!(!prune.status.success());
    assert!(
        stderr(&prune).contains("not supported by this port yet"),
        "{}",
        stderr(&prune)
    );
    let restore = cli(
        &state,
        "coder",
        &["worktree", "restore", "clean", "--repo", &repo_arg],
    );
    assert!(!restore.status.success());
    assert!(
        stderr(&restore).contains("not supported by this port yet"),
        "{}",
        stderr(&restore)
    );

    let not_repo = temporary.path().join("plain");
    std::fs::create_dir_all(&not_repo).unwrap();
    let missing = cli(
        &state,
        "coder",
        &["worktree", "list", "--repo", &not_repo.to_string_lossy()],
    );
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("Not inside a git repository"));
}

#[test]
fn help_and_completion_scripts_expose_the_new_command_surface() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let help = cli(&state, "coder", &["--help"]);
    assert!(help.status.success());
    let help = stdout(&help);
    for command in ["peer", "worktree", "connectors", "browser", "browse", "acp"] {
        assert!(help.contains(command), "{command} missing from {help}");
    }
    let bash = cli(&state, "coder", &["completion", "bash"]);
    assert!(bash.status.success(), "{}", stderr(&bash));
    let bash = stdout(&bash);
    for needle in [
        "peer",
        "worktree",
        "connectors",
        "browser",
        "browse",
        "acp",
        "check-updates",
        "configure",
        "close-profile",
        "accounts",
    ] {
        assert!(
            bash.contains(needle),
            "{needle} missing from bash completion"
        );
    }
    let fish = cli(&state, "coder", &["completion", "fish"]);
    assert!(fish.status.success(), "{}", stderr(&fish));
    let fish = stdout(&fish);
    for needle in [
        "-a peer",
        "-a worktree",
        "-a connectors",
        "-a browser",
        "-a browse",
        "-a acp",
        "check-updates",
        "prune",
        "restore",
    ] {
        assert!(
            fish.contains(needle),
            "{needle} missing from fish completion"
        );
    }
    let zsh = cli(&state, "coder", &["completion", "zsh"]);
    assert!(zsh.status.success(), "{}", stderr(&zsh));
    let zsh = stdout(&zsh);
    for needle in [
        "peer:",
        "worktree:",
        "connectors:",
        "browser:",
        "browse:",
        "acp:",
    ] {
        assert!(zsh.contains(needle), "{needle} missing from zsh completion");
    }
}
