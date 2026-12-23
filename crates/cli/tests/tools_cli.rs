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
fn unknown_toolsets_and_post_setup_are_refused() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let unknown = cli(
        &state,
        &["tools", "enable", "definitely-unknown", "--platform", "cli"],
    );
    assert!(!unknown.status.success());
    assert!(stderr(&unknown).contains("Unknown toolset 'definitely-unknown'"));
    let post = cli(&state, &["tools", "post-setup", "chromium"]);
    assert!(!post.status.success());
    assert!(stderr(&post).contains("not ported yet"));
}

#[test]
fn summary_and_bare_command_report_enabled_toolsets() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let bare = cli(&state, &["tools"]);
    assert!(bare.status.success(), "{}", stderr(&bare));
    let text = stdout(&bare);
    assert!(text.contains("Hermes Tool Configuration"));
    assert!(text.contains("cli"));
    assert!(text.contains("api_server"));
    assert!(text.contains("not ported yet"));

    let summary = cli(&state, &["tools", "--summary"]);
    assert!(summary.status.success());
    assert!(stdout(&summary).contains("cli"));
}
