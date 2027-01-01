#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use hermes_tools::checkpoints::{CheckpointManager, CheckpointSettings};
use serde_json::{Value, json};
use tempfile::TempDir;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_owned();
        let home = root.join("home");
        let project = root.join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(root.join("state")).unwrap();
        fs::write(root.join("state/config.yaml"), config).unwrap();
        Self {
            _dir: dir,
            root,
            home,
            project,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(self.root.join("state"));
        command
    }

    fn run_chat(&self, replies: &[Value], stdin: &str) -> Output {
        let replies_path = self.root.join("replies.json");
        fs::write(&replies_path, Value::Array(replies.to_vec()).to_string()).unwrap();
        let mut child = self
            .command()
            .args(["chat", "--fixture"])
            .arg(&replies_path)
            .args(["--toolset", "file", "--workspace"])
            .arg(&self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn write_call(id: &str, path: &str, content: &str) -> Value {
    json!({"reply":{"type":"tool_calls","calls":[
        {"id":id,"name":"write_file","arguments":{"path":path,"content":content}}
    ]}})
}

#[test]
fn interactive_rollback_lists_and_restores_a_checkpoint() {
    if !git_available() {
        return;
    }
    let fixture = Fixture::new("checkpoints:\n  enabled: true\n");
    fs::write(fixture.project.join("seed.txt"), "seed\n").unwrap();
    let output = fixture.run_chat(
        &[
            write_call("c1", "app.txt", "v1\n"),
            json!({"reply":{"type":"text","chunks":["done"]}}),
        ],
        "make it\no\n/rollback\n/rollback 1\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out = stdout(&output);
    assert!(out.contains("Checkpoints for"), "{out}");
    assert!(out.contains("before write_file"), "{out}");
    assert!(out.contains("Restored to checkpoint"), "{out}");
    assert!(
        out.contains("Chat turn undone to match restored file state."),
        "{out}"
    );
    assert!(!fixture.project.join("app.txt").exists());
    assert_eq!(
        fs::read_to_string(fixture.project.join("seed.txt")).unwrap(),
        "seed\n"
    );
    // The pre-tool snapshot lives under the profile's checkpoint store.
    assert!(fixture.root.join("state/checkpoints/store/HEAD").is_file());
}

#[test]
fn diff_session_shows_cumulative_checkpoint_diff_and_stat_mode() {
    if !git_available() {
        return;
    }
    let fixture = Fixture::new("checkpoints:\n  enabled: true\n");
    fs::write(fixture.project.join("seed.txt"), "seed\n").unwrap();
    let output = fixture.run_chat(
        &[
            write_call("c1", "app.txt", "v1\n"),
            json!({"reply":{"type":"text","chunks":["done"]}}),
        ],
        "make it\no\n/diff session\n/diff session --stat\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out = stdout(&output);
    assert!(out.contains("app.txt"), "{out}");
    assert!(out.contains("+v1"), "{out}");
    assert!(
        out.contains("file changed") || out.contains("insertion"),
        "{out}"
    );
    assert!(!out.contains("is not supported by this port yet"), "{out}");
}

#[test]
fn undo_names_changed_files_and_points_at_rollback() {
    if !git_available() {
        return;
    }
    let fixture = Fixture::new("checkpoints:\n  enabled: true\n");
    fs::write(fixture.project.join("seed.txt"), "seed\n").unwrap();
    let output = fixture.run_chat(
        &[
            write_call("c1", "app.txt", "v1\n"),
            json!({"reply":{"type":"text","chunks":["done"]}}),
        ],
        "make it\no\n/undo\n",
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out = stdout(&output);
    assert!(
        out.contains("Files changed in the undone turns: app.txt"),
        "{out}"
    );
    assert!(out.contains("Run /rollback to see checkpoints"), "{out}");
    // /undo rewinds only the conversation, not the file.
    assert_eq!(
        fs::read_to_string(fixture.project.join("app.txt")).unwrap(),
        "v1\n"
    );
}

#[test]
fn profile_rename_rekeys_checkpoint_history() {
    if !git_available() {
        return;
    }
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let cli = |args: &[&str]| -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .arg("--state-dir")
            .arg(&state)
            .args(args)
            .env("HOME", &home)
            .env("USERPROFILE", &home);
        command.output().unwrap()
    };
    let created = cli(&["profile", "create", "work", "--no-alias"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stdout)
    );
    let old_profile = hermes_tools::checkpoints::normalize_path(&state.join("profiles/work"));
    let project = old_profile.join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("note.txt"), "before\n").unwrap();
    let clock = std::sync::Arc::new(hermes_runtime::clock::FakeClock::new(1_700_000_000.0));
    let manager = CheckpointManager::from_profile(
        &old_profile,
        CheckpointSettings {
            enabled: true,
            ..CheckpointSettings::default()
        },
        Some("sess-rename"),
    )
    .with_clock(clock);
    manager.begin_turn();
    assert!(manager.ensure_checkpoint(&project.to_string_lossy(), "before rename"));
    let checkpoint = manager.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    let renamed = cli(&["profile", "rename", "work", "job"]);
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stdout)
    );
    let new_profile = hermes_tools::checkpoints::normalize_path(&state.join("profiles/job"));
    let new_project = new_profile.join("project");
    let new_manager = CheckpointManager::from_profile(
        &new_profile,
        CheckpointSettings {
            enabled: true,
            ..CheckpointSettings::default()
        },
        Some("sess-rename"),
    );
    let entries = new_manager.list_checkpoints(&new_project.to_string_lossy());
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].hash, checkpoint);
    fs::write(new_project.join("note.txt"), "after\n").unwrap();
    let restored = new_manager.restore(&new_project.to_string_lossy(), &checkpoint, None, false);
    assert!(restored.success, "{restored:?}");
    assert_eq!(
        fs::read_to_string(new_project.join("note.txt")).unwrap(),
        "before\n"
    );
    let old_profile_ref = state.join("profiles/work");
    assert!(!old_profile_ref.exists());
}
