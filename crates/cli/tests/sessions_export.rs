use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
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

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

async fn session_with_secret(profile: &Path, id: &str) -> SessionId {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: format!("use token sk-{} please", "De2f".repeat(6)),
        }])
        .await
        .unwrap();
    id
}

async fn session_with_messages(profile: &Path, id: &str) -> SessionId {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_owned(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "hello export".into(),
            },
            Message::Assistant {
                content: "done".into(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    id
}

fn run(state: &Path, args: &[&str]) -> Output {
    let mut full = vec!["sessions", "export"];
    full.extend_from_slice(args);
    cli(state, &full)
}

#[tokio::test]
async fn jsonl_exports_to_a_file_with_spaces_stdout_and_a_directory() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "exp-1").await;
    let spaced = temp.path().join("my exports");
    std::fs::create_dir_all(&spaced).unwrap();
    let file = spaced.join("out file.jsonl");
    let output = run(&state, &["--session-id", "exp-", file.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("Exported 1 session to"),
        "{}",
        stdout(&output)
    );
    let line = std::fs::read_to_string(&file).unwrap();
    let record: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(record["id"], "exp-1");
    assert_eq!(record["messages"][0]["content"], "hello export");

    let dir_out = run(&state, &["--session-id", "exp-1", spaced.to_str().unwrap()]);
    assert!(dir_out.status.success(), "{}", stdout(&dir_out));
    assert!(spaced.join("hermes_session_exp-1.jsonl").is_file());

    let piped = run(&state, &["--session-id", "exp-1", "-"]);
    assert!(
        stdout(&piped).contains("\"id\":\"exp-1\""),
        "{}",
        stdout(&piped)
    );

    let missing_output = run(&state, &["--session-id", "exp-1"]);
    assert!(!missing_output.status.success());
    assert!(stdout(&missing_output).contains("JSONL export requires an output path"));
}

#[tokio::test]
async fn missing_sessions_and_unusable_combinations_fail_with_upstream_text() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "exp-1").await;
    let missing = run(&state, &["--session-id", "nope", "-"]);
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("No session 'nope'. Run: hermes sessions list"));
    let html = run(&state, &["--session-id", "exp-1", "--format", "html"]);
    assert!(stdout(&html).contains("HTML export requires an output file path."));
    let md_stdout = run(&state, &["--session-id", "exp-1", "--format", "md", "-"]);
    assert!(stdout(&md_stdout).contains("only supported with --format jsonl"));
    let bulk = run(
        &state,
        &["--format", "md", temp.path().join("o").to_str().unwrap()],
    );
    assert!(!bulk.status.success());
    assert!(stdout(&bulk).contains("Refusing bulk export without a filter."));
    let bad = run(&state, &["--format", "md", "--after", "yesterday"]);
    assert!(stdout(&bad).contains("Error: Invalid value for --after"));
    let dry = run(&state, &["--dry-run", "-"]);
    assert!(stdout(&dry).contains("--dry-run requires at least one filter."));
}

#[tokio::test]
async fn markdown_has_frontmatter_digest_manifest_and_refuses_overwrite() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "exp-1").await;
    let dir = temp.path().join("md out");
    let output = run(
        &state,
        &[
            "--session-id",
            "exp-1",
            "--format",
            "md",
            dir.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("Exported 1 session (2 messages) to"),
        "{}",
        stdout(&output)
    );
    let path = dir.join("exp-1-session.md");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\nsession_id: \"exp-1\""), "{text}");
    assert!(text.contains("format: \"md\""), "{text}");
    assert!(text.contains("### User\n"), "{text}");
    assert!(text.contains("- SHA256 of exported body: `"), "{text}");
    let manifest = std::fs::read_to_string(dir.join("manifest.jsonl")).unwrap();
    assert!(manifest.contains("\"session_id\":\"exp-1\""), "{manifest}");

    let again = run(
        &state,
        &[
            "--session-id",
            "exp-1",
            "--format",
            "md",
            dir.to_str().unwrap(),
        ],
    );
    assert!(!again.status.success());
    assert!(
        stdout(&again).contains("Export already exists"),
        "{}",
        stdout(&again)
    );
    let forced = run(
        &state,
        &[
            "--session-id",
            "exp-1",
            "--format",
            "md",
            "--force",
            dir.to_str().unwrap(),
        ],
    );
    assert!(forced.status.success(), "{}", stdout(&forced));
}

#[tokio::test]
async fn bulk_markdown_export_filters_dry_runs_and_skips_existing() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "bulk-1").await;
    session_with_messages(&profile, "bulk-2").await;
    let dir = temp.path().join("bulk");
    let dry = run(
        &state,
        &[
            "--format",
            "md",
            "--newer-than",
            "1d",
            "--dry-run",
            dir.to_str().unwrap(),
        ],
    );
    assert!(dry.status.success(), "{}", stdout(&dry));
    assert!(
        stdout(&dry).contains("Would export 2 session(s) (last active after"),
        "{}",
        stdout(&dry)
    );
    assert!(!dir.exists());
    let none = run(
        &state,
        &["--format", "md", "--older-than", "1d", "--dry-run"],
    );
    assert!(
        stdout(&none).contains("Would export 0 session(s)"),
        "{}",
        stdout(&none)
    );
    let output = run(
        &state,
        &[
            "--format",
            "md",
            "--newer-than",
            "1d",
            dir.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("Exported 2 session(s) to"),
        "{}",
        stdout(&output)
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("manifest.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let repeat = run(
        &state,
        &[
            "--format",
            "md",
            "--newer-than",
            "1d",
            dir.to_str().unwrap(),
        ],
    );
    assert!(
        stdout(&repeat).contains("Skipping existing export"),
        "{}",
        stdout(&repeat)
    );
    assert!(
        stdout(&repeat).contains("Exported 0 session(s)"),
        "{}",
        stdout(&repeat)
    );
}

#[tokio::test]
async fn only_user_prompts_exports_jsonl_and_markdown() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_secret(&profile, "p-1").await;
    let out = run(
        &state,
        &["--session-id", "p-1", "--only", "user-prompts", "--redact"],
    );
    assert!(out.status.success(), "{}", stdout(&out));
    let record: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(record["session_id"], "p-1");
    assert_eq!(record["index"], 1);
    assert!(!record["text"].as_str().unwrap().contains("sk-De2f"));
    let md = run(
        &state,
        &[
            "--session-id",
            "p-1",
            "--only",
            "user-prompts",
            "--format",
            "md",
        ],
    );
    assert!(
        stdout(&md).contains("# User prompts for session p-1"),
        "{}",
        stdout(&md)
    );
}

#[tokio::test]
async fn delete_after_verified_removes_the_exported_session() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "del-1").await;
    let dir = temp.path().join("d");
    let needs_yes = run(
        &state,
        &[
            "--session-id",
            "del-1",
            "--format",
            "qmd",
            "--delete-after-verified",
            dir.to_str().unwrap(),
        ],
    );
    assert!(stdout(&needs_yes).contains("--delete-after-verified requires --yes."));
    let output = run(
        &state,
        &[
            "--session-id",
            "del-1",
            "--format",
            "qmd",
            "--delete-after-verified",
            "--yes",
            dir.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("Deleted exported session 'del-1'."),
        "{}",
        stdout(&output)
    );
    let listed = stdout(&cli(&state, &["sessions", "list", "--all"]));
    assert!(!listed.contains("del-1"), "{listed}");
}

#[tokio::test]
async fn hostile_session_ids_cannot_escape_the_export_directory() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "..evil").await;
    let dir = temp.path().join("safe");
    let output = run(
        &state,
        &[
            "--session-id",
            "..evil",
            "--format",
            "md",
            dir.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        assert!(entry.path().starts_with(&dir));
    }
    assert!(!temp.path().join("evil-session.md").exists());
}

#[tokio::test]
async fn html_exports_a_single_session() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    session_with_messages(&profile, "h-1").await;
    let file = temp.path().join("page.html");
    let output = run(
        &state,
        &[
            "--session-id",
            "h-1",
            "--format",
            "html",
            file.to_str().unwrap(),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(stdout(&output).contains("(HTML)"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(&file).unwrap().contains("<html"));
}
