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
fn verdicts_and_exit_codes_follow_the_guards() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");

    let safe = cli(&state, &["approvals", "test", "ls", "-la"]);
    assert!(safe.status.success());
    assert!(stdout(&safe).contains("verdict : allow"));

    let dangerous = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert_eq!(dangerous.status.code(), Some(2));
    assert!(stdout(&dangerous).contains("verdict : ask-approval"));

    let hardline = cli(&state, &["approvals", "test", "--", "rm", "-rf", "/"]);
    assert_eq!(hardline.status.code(), Some(3));
    assert!(stdout(&hardline).contains("verdict : hardline-deny"));
    assert!(stdout(&hardline).contains("hardline"));
}

#[test]
fn allowlist_and_mode_off_bypass_dangerous_patterns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "command_allowlist:\n  - sudo -s\n");
    let allowed = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(allowed.status.success());
    let text = stdout(&allowed);
    assert!(text.contains("verdict : allow"), "{text}");
    assert!(text.contains("matches command_allowlist"), "{text}");

    let profile = state.join("profiles/coder");
    std::fs::write(profile.join("config.yaml"), "approvals:\n  mode: off\n").unwrap();
    let bypass = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(bypass.status.success());
    assert!(stdout(&bypass).contains("approval bypass active"));

    std::fs::write(
        profile.join("config.yaml"),
        "approvals:\n  mode: off\ncommand_allowlist:\n  - sudo -s\n",
    )
    .unwrap();
    let hardline = cli(&state, &["approvals", "test", "--", "rm", "-rf", "/"]);
    assert_eq!(hardline.status.code(), Some(3));
}

#[test]
fn json_output_reports_the_verdict() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(&state, &["approvals", "test", "--json", "sudo", "-s"]);
    assert_eq!(output.status.code(), Some(2));
    let data: serde_json::Value = serde_json::from_str(stdout(&output).trim()).unwrap();
    assert_eq!(data["verdict"], "ask-approval");
    assert_eq!(data["exit_code"], 2);
    assert!(data["detail"].as_str().unwrap().contains("dangerous"));
}

#[test]
fn profile_env_yolo_mode_bypasses_dangerous_patterns() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "model:\n  default: test\n");
    std::fs::write(profile.join(".env"), "HERMES_YOLO_MODE=true\n").unwrap();
    let output = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("verdict : allow"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn container_backend_skips_guards_and_trace_is_listed() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let output = cli(
        &state,
        &["approvals", "test", "--env-type", "docker", "sudo", "-s"],
    );
    assert!(output.status.success());
    assert!(stdout(&output).contains("isolated container backend"));
    let text = stdout(&cli(&state, &["approvals", "test", "ls"]));
    assert!(text.contains("normalized trace"), "{text}");
    assert!(text.contains("  - ls"), "{text}");
}

#[test]
fn sudo_stdin_guard_and_user_deny_rules_block_before_the_bypass() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "approvals:\n  mode: off\n  deny:\n    - \"git push *\"\n",
    );
    let sudo = cli(&state, &["approvals", "test", "--", "sudo", "-S", "ls"]);
    assert_eq!(sudo.status.code(), Some(3));
    assert!(stdout(&sudo).contains("sudo password guessing via stdin"));
    let bundled = cli(&state, &["approvals", "test", "--", "sudo", "-ES", "ls"]);
    assert_eq!(bundled.status.code(), Some(3));
    // `-uS` is `-u S`: the user name takes the S
    let operand = cli(&state, &["approvals", "test", "--", "sudo", "-uS", "ls"]);
    assert_eq!(operand.status.code(), Some(0), "{}", stdout(&operand));

    let denied = cli(
        &state,
        &["approvals", "test", "--", "git", "push", "origin"],
    );
    assert_eq!(denied.status.code(), Some(3));
    let text = stdout(&denied);
    assert!(text.contains("verdict : user-deny"), "{text}");
    assert!(text.contains("rule    : git push *"), "{text}");

    // the executable projection folds the basename and quote removal
    let projected = cli(
        &state,
        &["approvals", "test", "--", "/usr/bin/git", "\"push\"", "x"],
    );
    assert_eq!(projected.status.code(), Some(3), "{}", stdout(&projected));

    // even an isolated container backend honours approvals.deny
    let container = cli(
        &state,
        &[
            "approvals",
            "test",
            "--env-type",
            "docker",
            "--",
            "git",
            "push",
            "x",
        ],
    );
    assert_eq!(container.status.code(), Some(3));
}

#[test]
fn deny_projections_follow_eval_env_split_quotes_and_data_boundaries() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        "approvals:\n  mode: off\n  deny:\n    - \"sudo\"\n    - \"sudo *\"\n",
    );
    std::fs::write(profile.join(".env"), "SUDO_PASSWORD=configured\n").unwrap();
    let denied = [
        vec!["eval", "'sudo -n id -u'"],
        vec!["eval", "sudo -n id -u"],
        vec!["eval", "--", "'sudo -n id -u'"],
        vec!["bash", "-c", "\"eval 'sudo -n id -u'\""],
        vec!["env", "-S", "'${SYNTHETIC} sudo -n id -u'"],
        vec!["env", "-S", "'${SYNTHETIC}sudo -n id -u'"],
        vec!["env", "-S", "'sudo -n id -u ${SYNTHETIC}'"],
        vec!["env", "-S", "'${SYNTHETIC}'", "sudo", "-n", "id", "-u"],
        vec!["env", "-S", "'A=${SYNTHETIC} ${OTHER} sudo -n id -u'"],
        vec!["/usr/bin/sudo", "-n", "id", "-u"],
        vec!["sudo", "-n", "id", "-u"],
        vec!["true", "&&", "/usr/bin/sudo", "-n", "id", "-u"],
        vec!["(", "/usr/bin/sudo", "-n", "id", "-u", ")"],
        vec!["bash", "-lc", "'env -i /usr/bin/sudo -n id -u'"],
    ];
    for words in denied {
        let mut args = vec!["approvals", "test", "--"];
        args.extend(words.iter().copied());
        let output = cli(&state, &args);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{words:?}: {}",
            stdout(&output)
        );
        assert!(stdout(&output).contains("verdict : user-deny"), "{words:?}");
    }
    let allowed = [
        vec!["echo", "\"sudo -n id -u\""],
        vec!["printf", "'ok && sudo -n id -u'"],
        vec!["command", "-v", "sudo"],
        vec!["env", "-S", "'printf %s; sudo -n id'"],
        vec!["env", "-S", "'echo sudo $V'"],
        vec!["echo", "eval", "sudo", "-n", "id"],
        vec!["eval", "'printf %s sudo'"],
        vec!["env", "-S", "'printf %s \\${IGNORED} sudo'"],
        vec!["env", "-S", "'true ${SYNTHETIC}; sudo -n id'"],
        vec!["git", "log", "--grep='sudo -n id'"],
        vec!["echo", "ok", "#", ";", "sudo", "-n", "id", "-u"],
    ];
    for words in allowed {
        let mut args = vec!["approvals", "test", "--"];
        args.extend(words.iter().copied());
        let output = cli(&state, &args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{words:?}: {}",
            stdout(&output)
        );
        assert!(
            stdout(&output).contains("verdict : allow"),
            "{words:?}: {}",
            stdout(&output)
        );
    }
    // The executable projection dequotes the shell word, while data stays data.
    let profile = state.join("profiles/coder");
    std::fs::write(
        profile.join("config.yaml"),
        "approvals:\n  deny:\n    - \"git status\"\n    - \"/usr/bin/sudo -n id -u\"\n",
    )
    .unwrap();
    for words in [
        vec!["git", "\"status\""],
        vec!["git", "'status'"],
        vec!["git", "\\status"],
        vec!["env", "git", "st\"\"atus"],
    ] {
        let mut args = vec!["approvals", "test", "--"];
        args.extend(words.iter().copied());
        let output = cli(&state, &args);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{words:?}: {}",
            stdout(&output)
        );
    }
    for words in [
        vec!["git", "\"sta tus\""],
        vec!["git", "log", "--grep='git status'"],
        vec!["echo", "git status"],
    ] {
        let mut args = vec!["approvals", "test", "--"];
        args.extend(words.iter().copied());
        let output = cli(&state, &args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{words:?}: {}",
            stdout(&output)
        );
    }
    // The path-specific projection keeps the executable path for a path rule and rejects a
    // different directory.
    let output = cli(
        &state,
        &["approvals", "test", "--", "/opt/bin/sudo", "-n", "id", "-u"],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
}

#[test]
fn deny_and_sudo_walks_refuse_unreadable_carrier_chains() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(
        &state,
        "approvals:\n  mode: off\n  deny:\n    - \"sudo *\"\n",
    );
    let nine_evals = format!("{}sudo -n id -u", "eval ".repeat(9));
    let output = cli(&state, &["approvals", "test", "--", &nine_evals]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    assert!(stdout(&output).contains("command parser limit exceeded"));
    let chain = format!("{}ls", "env -S '${SYNTHETIC}' ".repeat(60));
    let output = cli(&state, &["approvals", "test", "--", &chain]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    assert!(stdout(&output).contains("command parser limit exceeded"));
    let env_nine = format!("env {}-S 'sudo -n id -u'", "-S '${SYNTHETIC}' ".repeat(9));
    let output = cli(&state, &["approvals", "test", "--", &env_nine]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("command parser limit exceeded"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn parser_budget_scan_incomplete_verdicts_follow_upstream() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let grep = r#"v=$(grep -o "[^\"]*" f)"#;
    let grep_500 = vec![grep; 500].join("\n");
    let output = cli(&state, &["approvals", "test", "--", &grep_500]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("verdict : ask-approval"), "{text}");
    assert!(text.contains("command too complex to scan fully"), "{text}");
    assert!(
        text.contains("hardline scan could not read the whole command"),
        "{text}"
    );

    // A parser-limit refusal is a hardline deny.
    let nested = format!("echo {}x{}", "$(".repeat(40), ")".repeat(40));
    let output = cli(&state, &["approvals", "test", "--", &nested]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    assert!(stdout(&output).contains("command parser limit exceeded"));

    // Even padded, a hardline verb still refuses (linear fallback when the budget trips).
    let padded = format!("{}\ntrue; reboot", vec![grep; 800].join("\n"));
    let output = cli(&state, &["approvals", "test", "--", &padded]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("verdict : hardline-deny"),
        "{}",
        stdout(&output)
    );

    // Under yolo / mode=off an unread command refuses as scan-incomplete-deny.
    let profile = state.join("profiles/coder");
    std::fs::write(profile.join("config.yaml"), "approvals:\n  mode: off\n").unwrap();
    let output = cli(&state, &["approvals", "test", "--", &grep_500]);
    assert_eq!(output.status.code(), Some(3), "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("verdict : scan-incomplete-deny"), "{text}");
    assert!(text.contains("too complex to scan fully"), "{text}");

    // An allowlist entry never pre-approves an unread command.
    std::fs::write(
        profile.join("config.yaml"),
        "command_allowlist:\n  - \"*\"\n",
    )
    .unwrap();
    let output = cli(&state, &["approvals", "test", "--", &grep_500]);
    assert_eq!(output.status.code(), Some(2), "{}", stdout(&output));
}

#[test]
fn the_pattern_key_is_printed_as_a_python_repr() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "{}\n");
    let text = stdout(&cli(&state, &["approvals", "test", "--", "sudo", "-s"]));
    assert!(
        text.contains("(pattern key: 'sudo with privilege flag"),
        "{text}"
    );
}

#[test]
fn permanent_sqlite_grants_are_consulted_without_config_allowlist() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state, "model:\n  default: test\n");
    // A clean profile without a sessions store starts read-only and does not create one.
    let before = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert_eq!(before.status.code(), Some(2), "{}", stdout(&before));
    assert!(!profile.join("sessions.sqlite3").exists());

    // Import the upstream allowlist into the profile approval store.
    let source = temporary.path().join("upstream-config.yaml");
    std::fs::write(&source, "command_allowlist:\n  - sudo -s\n").unwrap();
    let imported = cli(
        &state,
        &[
            "approvals",
            "import-allowlist",
            "--source",
            source.to_str().unwrap(),
        ],
    );
    assert!(imported.status.success(), "{}", stdout(&imported));
    let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO permanent_approvals(tool, rule) VALUES('terminal', 'rm -rf ~/project/build')",
            [],
        )
        .unwrap();
    // Config carries no command_allowlist; the imported permanent row still allows the command.
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    let allowed = cli(&state, &["approvals", "test", "sudo", "-s"]);
    assert!(allowed.status.success(), "{}", stdout(&allowed));
    let text = stdout(&allowed);
    assert!(text.contains("verdict : allow"), "{text}");
    assert!(text.contains("permanently approved"), "{text}");
    assert!(text.contains("approval store"), "{text}");

    // A `terminal` permanent grant saved by an `always` answer is consulted the same way.
    let saved = cli(
        &state,
        &["approvals", "test", "rm", "-rf", "~/project/build"],
    );
    assert!(saved.status.success(), "{}", stdout(&saved));
    assert!(
        stdout(&saved).contains("approval store"),
        "{}",
        stdout(&saved)
    );

    // Hardline commands remain blocked even with a store grant.
    connection
        .execute(
            "INSERT INTO permanent_approvals(tool, rule) VALUES('command_allowlist', 'rm -rf /')",
            [],
        )
        .unwrap();
    let hardline = cli(&state, &["approvals", "test", "--", "rm", "-rf", "/"]);
    assert_eq!(hardline.status.code(), Some(3), "{}", stdout(&hardline));
}
