#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use tempfile::TempDir;

const BUNDLE: &str = "[IMPORTANT: The user has invoked the \"/clean /work\" skill bundle, loaded together. The full skill content is loaded below.]\nSkills loaded: clean, work\nUser instruction: tidy up\n\n[Loaded as part of the bundle: clean]\nbody";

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
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    profile
}

async fn seed_session(profile: &Path, id: &str, content: &str, title: &str) -> SqliteSession {
    let id: SessionId = id.parse().unwrap();
    let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: content.to_owned(),
            },
            Message::Assistant {
                content: "done".to_owned(),
                reasoning: Vec::new(),
            },
        ])
        .await
        .unwrap();
    session.set_title(title.to_owned()).await.unwrap();
    session
}

#[tokio::test]
async fn dry_run_and_apply_retitle_skill_scaffolded_sessions() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let scaffolded = seed_session(&profile, "skill-1", BUNDLE, "Skill Body Title").await;
    let plain = seed_session(&profile, "plain-1", "just a normal request", "Normal").await;
    drop(plain);

    let dry = stdout(&cli(&state, &["sessions", "retitle-skills"]));
    assert!(
        dry.contains("1 session(s) opened with a /skill (dry run \u{2014} pass --apply to write):"),
        "{dry}"
    );
    assert!(dry.contains("skill-1"), "{dry}");
    assert!(dry.contains("\"Skill Body Title\""), "{dry}");
    assert!(dry.contains("\u{2192} \"tidy up\""), "{dry}");
    assert!(!dry.contains("plain-1"), "{dry}");
    assert_eq!(
        scaffolded.title().await.unwrap().as_deref(),
        Some("Skill Body Title")
    );
    drop(scaffolded);

    let applied = stdout(&cli(&state, &["sessions", "retitle-skills", "--apply"]));
    assert!(
        applied.contains("\u{2713} Re-titled 1 session(s)."),
        "{applied}"
    );
    let reopened: SessionId = "skill-1".parse().unwrap();
    let reopened = SqliteSession::open(profile.clone(), reopened, true)
        .await
        .unwrap();
    assert_eq!(reopened.title().await.unwrap().as_deref(), Some("tidy up"));
    drop(reopened);

    let again = stdout(&cli(&state, &["sessions", "retitle-skills"]));
    assert!(
        again.contains("every title already reflects the user's request."),
        "{again}"
    );
}

#[tokio::test]
async fn duplicate_titles_are_deduped() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let first = seed_session(&profile, "skill-1", BUNDLE, "One").await;
    let second = seed_session(&profile, "skill-2", BUNDLE, "Two").await;

    drop(first);
    drop(second);
    let applied = stdout(&cli(&state, &["sessions", "retitle-skills", "--apply"]));
    assert!(applied.contains("Re-titled 2 session(s)."), "{applied}");
    let mut titles = Vec::new();
    for id in ["skill-1", "skill-2"] {
        let id: SessionId = id.parse().unwrap();
        let session = SqliteSession::open(profile.clone(), id, true)
            .await
            .unwrap();
        titles.push(session.title().await.unwrap());
        drop(session);
    }
    assert!(titles.contains(&Some("tidy up".to_owned())), "{titles:?}");
    assert!(
        titles.contains(&Some("tidy up #2".to_owned())),
        "{titles:?}"
    );
}

#[tokio::test]
async fn plain_sessions_report_no_candidates() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let plain = seed_session(&profile, "plain-1", "just a normal request", "Normal").await;
    drop(plain);

    let output = stdout(&cli(&state, &["sessions", "retitle-skills"]));
    assert!(
        output.contains("No sessions were titled from a /skill invocation."),
        "{output}"
    );
}

#[tokio::test]
async fn ignores_skill_scaffolds_that_are_not_the_first_user_message() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let id: SessionId = "later-skill".parse().unwrap();
    let mut session = SqliteSession::open(profile.clone(), id, false)
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: "first normal request".into(),
        }])
        .await
        .unwrap();
    session
        .append(&[Message::Assistant {
            content: "ok".into(),
            reasoning: Vec::new(),
        }])
        .await
        .unwrap();
    session
        .append(&[Message::User {
            content: BUNDLE.into(),
        }])
        .await
        .unwrap();
    session.set_title("Later skill".into()).await.unwrap();
    drop(session);

    let output = cli(&state, &["sessions", "retitle-skills"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("No sessions were titled from a /skill invocation."),
        "{}",
        stdout(&output)
    );
}

#[tokio::test]
async fn ignores_skill_scaffolds_after_the_first_user_message() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let id: SessionId = "later-skill-abc".parse().unwrap();
    let mut session = SqliteSession::open(profile.clone(), id.clone(), false)
        .await
        .unwrap();
    session
        .append(&[
            Message::User {
                content: "first normal request".into(),
            },
            Message::Assistant {
                content: "done".into(),
                reasoning: Vec::new(),
            },
            Message::User {
                content: BUNDLE.into(),
            },
        ])
        .await
        .unwrap();
    session.set_title("Normal title".into()).await.unwrap();
    drop(session);

    let output = cli(&state, &["sessions", "retitle-skills"]);
    assert!(output.status.success(), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("No sessions were titled from a /skill invocation."),
        "{}",
        stdout(&output)
    );
}
