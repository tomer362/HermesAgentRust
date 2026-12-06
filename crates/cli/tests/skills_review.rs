#![forbid(unsafe_code)]

//! `/skills pending|approve|reject|diff|approval` over staged `skill_manage` writes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

const SKILL: &str =
    "---\nname: demo\ndescription: Use when demoing. Shows things.\n---\n# Demo\nStep one.\n";

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_owned();
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::create_dir(root.join("home")).unwrap();
        std::fs::write(state.join("config.yaml"), config).unwrap();
        Self {
            _dir: dir,
            root,
            state,
        }
    }

    fn stage(&self, id: &str, created: f64, summary: &str, payload: &Value) {
        let directory = self.state.join("pending/skills");
        std::fs::create_dir_all(&directory).unwrap();
        let record = json!({
            "id": id, "subsystem": "skills", "action": payload["action"],
            "summary": summary, "origin": "foreground", "created_at": created,
            "payload": payload,
        });
        std::fs::write(directory.join(format!("{id}.json")), record.to_string()).unwrap();
    }

    fn pending(&self, id: &str) -> PathBuf {
        self.state.join(format!("pending/skills/{id}.json"))
    }

    fn skill_file(&self, rel: &str) -> PathBuf {
        self.state.join("skills").join(rel)
    }

    fn chat(&self, replies: Value, stdin: &str, extra: &[&str]) -> Output {
        let path = self.root.join("replies.json");
        std::fs::write(&path, replies.to_string()).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", self.root.join("home"))
            .arg("--state-dir")
            .arg(&self.state)
            .args(["chat", "--fixture"])
            .arg(&path)
            .args(extra)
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
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn slash(&self, commands: &str) -> String {
        let output = self.chat(json!([]), commands, &[]);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

fn create_payload() -> Value {
    json!({"action": "create", "name": "demo", "content": SKILL})
}

#[test]
fn bare_listing_pending_and_empty_states() {
    let fixture = Fixture::new("skills:\n  write_approval: true\n");
    let out = fixture.slash("/skills pending\n");
    assert!(out.contains("No pending skills writes."), "{out}");
    fixture.stage("bbbb2222", 2.0, "second", &create_payload());
    fixture.stage("aaaa1111", 1.0, "first", &create_payload());
    let out = fixture.slash("/skills pending\n");
    let first = out.find("aaaa1111  first").expect(&out);
    assert!(first < out.find("bbbb2222  second").expect(&out));
    assert!(out.contains("Pending skills writes (2):"), "{out}");
    assert!(
        out.contains("Apply: /skills approve <id>   Reject: /skills reject <id>"),
        "{out}"
    );
    assert!(out.contains("Review full diff: /skills diff <id>"), "{out}");
    let out = fixture.slash("/skills approve\n/skills reject\n/skills diff\n");
    assert!(
        out.contains("Usage: /skills approve|reject <id>  (or 'all')"),
        "{out}"
    );
    assert!(out.contains("Usage: /skills diff <id>"), "{out}");
}

#[test]
fn approve_applies_through_skill_manage_and_discards() {
    let fixture = Fixture::new("skills:\n  write_approval: true\n");
    fixture.stage("aaaa1111", 1.0, "create 'demo'", &create_payload());
    let out = fixture.slash("/skills approve aaaa1111\n/skills approve aaaa1111\n");
    assert!(out.contains("Approved 1 skills write(s)."), "{out}");
    assert!(
        out.contains("No pending skills writes."),
        "second approve finds nothing: {out}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.skill_file("demo/SKILL.md")).unwrap(),
        SKILL
    );
    assert!(!fixture.pending("aaaa1111").exists());
}

#[test]
fn approve_reports_failures_and_keeps_the_record() {
    let fixture = Fixture::new("{}\n");
    fixture.stage(
        "aaaa1111",
        1.0,
        "bad",
        &json!({"action": "delete", "name": "missing"}),
    );
    fixture.stage("bbbb2222", 2.0, "good", &create_payload());
    let out = fixture.slash("/skills approve all\n/skills approve nope\n");
    assert!(out.contains("Approved 1 skills write(s)."), "{out}");
    assert!(
        out.contains("Failed:\n  aaaa1111: Skill 'missing' not found"),
        "{out}"
    );
    assert!(
        out.contains("No pending skills write with id 'nope'."),
        "{out}"
    );
    assert!(fixture.pending("aaaa1111").exists());
    assert!(!fixture.pending("bbbb2222").exists());
}

#[cfg(unix)]
#[test]
fn approve_uses_the_symlink_safe_write_path() {
    let fixture = Fixture::new("{}\n");
    let outside = TempDir::new().unwrap();
    std::fs::create_dir_all(fixture.state.join("skills")).unwrap();
    std::os::unix::fs::symlink(outside.path(), fixture.state.join("skills/linked")).unwrap();
    fixture.stage(
        "aaaa1111",
        1.0,
        "escape",
        &json!({"action": "create", "name": "evil", "category": "linked", "content": SKILL}),
    );
    let out = fixture.slash("/skills approve aaaa1111\n");
    assert!(out.contains("Approved 0 skills write(s)."), "{out}");
    assert!(out.contains("symbolic links are not followed"), "{out}");
    assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    assert!(fixture.pending("aaaa1111").exists());
}

#[test]
fn reject_one_all_and_unknown_ids() {
    let fixture = Fixture::new("{}\n");
    fixture.stage("aaaa1111", 1.0, "a", &create_payload());
    fixture.stage("bbbb2222", 2.0, "b", &create_payload());
    fixture.stage("cccc3333", 3.0, "c", &create_payload());
    let out = fixture.slash(
        "/skills reject aaaa1111\n/skills deny ../x\n/skills reject all\n/skills drop all\n",
    );
    assert!(
        out.contains("Rejected pending skills write 'aaaa1111'."),
        "{out}"
    );
    assert!(
        out.contains("No pending skills write with id '../x'."),
        "{out}"
    );
    assert!(out.contains("Rejected 2 pending skills write(s)."), "{out}");
    assert!(out.contains("Rejected 0 pending skills write(s)."), "{out}");
    assert!(!Path::new(&fixture.state.join("skills/demo")).exists());
}

#[test]
fn diff_shows_create_content_unified_diff_and_batch_ops() {
    let fixture = Fixture::new("{}\n");
    let skill = fixture.skill_file("demo");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), SKILL).unwrap();
    fixture.stage("aaaa1111", 1.0, "create 'x'", &create_payload());
    fixture.stage(
        "bbbb2222",
        2.0,
        "patch 'demo' SKILL.md (+1/-1 lines)",
        &json!({"action": "patch", "name": "demo", "old_string": "Step one.", "new_string": "Step two."}),
    );
    fixture.stage(
        "cccc3333",
        3.0,
        "delete skill 'demo'",
        &json!({"action": "delete", "name": "demo"}),
    );
    fixture.stage(
        "dddd4444",
        4.0,
        "batch",
        &json!({"action": "batch", "operations": [
            {"action": "create", "name": "fresh", "content": SKILL.replace("demo", "fresh")},
            {"action": "patch", "name": "fresh", "old_string": "Step one.", "new_string": "Step 1."},
            {"action": "remove_file", "name": "demo", "file_path": "assets/a"},
        ]}),
    );
    fixture.stage(
        "eeee5555",
        5.0,
        "bad patch",
        &json!({"action": "patch", "name": "demo", "old_string": "not there", "new_string": "x"}),
    );
    let out = fixture.slash(
        "/skills diff aaaa1111\n/skills diff bbbb2222\n/skills diff cccc3333\n/skills diff dddd4444\n/skills diff eeee5555\n/skills diff zzzz\n",
    );
    assert!(
        out.contains("# Pending skill write aaaa1111: create 'x'\n\n---\nname: demo"),
        "{out}"
    );
    assert!(
        out.contains("--- a/SKILL.md\n+++ b/SKILL.md\n@@ -3,4 +3,4 @@"),
        "{out}"
    );
    assert!(out.contains("-Step one.\n+Step two."), "{out}");
    assert!(out.contains("delete skill 'demo'"), "{out}");
    assert!(out.contains("## op 1/3: create 'fresh'"), "{out}");
    assert!(
        out.contains("## op 2/3: patch 'fresh' SKILL.md (+1/-1 lines)"),
        "{out}"
    );
    assert!(out.contains("-Step one.\n+Step 1."), "{out}");
    assert!(
        out.contains("remove file: assets/a from skill 'demo'"),
        "{out}"
    );
    assert!(out.contains("(patch would fail:"), "{out}");
    assert!(
        out.contains("No pending skill write with id 'zzzz'."),
        "{out}"
    );
}

#[test]
fn approval_subcommand_reports_state_and_config_command() {
    let fixture = Fixture::new("skills:\n  write_approval: true\n");
    let out = fixture.slash("/skills approval\n/skills mode off\n/skills approval maybe\n");
    assert!(
        out.contains("skills.write_approval = on\nSet with: /skills approval <on|off>"),
        "{out}"
    );
    assert!(
        out.contains("hermes config set skills.write_approval false"),
        "{out}"
    );
    assert!(
        out.contains("Invalid value 'maybe'. Use: on or off."),
        "{out}"
    );
}

#[test]
fn other_skills_subcommands_are_not_supported_yet() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.chat(json!([]), "/skills search foo\n", &[]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("/skills search foo is not supported"), "{err}");
}
