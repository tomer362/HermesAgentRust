#![forbid(unsafe_code)]

//! Interactive slash-command parity: `/reasoning`, `/profile`, `/config`, `/tools`,
//! `/toolsets`, `/skills list|inspect`, `/goal`, `/cron`, `/branch` (`/fork`) and `/rewind`.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().to_owned();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(root.join("state")).unwrap();
        std::fs::write(root.join("state/config.yaml"), config).unwrap();
        Self {
            _dir: dir,
            root,
            home,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env("HOME", &self.home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(self.root.join("state"));
        command
    }

    fn replies(&self, replies: &[Value]) -> PathBuf {
        let path = self.root.join("replies.json");
        std::fs::write(&path, Value::Array(replies.to_vec()).to_string()).unwrap();
        path
    }

    fn run_with(&self, extra: &[&str], replies: Vec<Value>, stdin: &str) -> Output {
        let replies = self.replies(&replies);
        let mut command = self.command();
        command
            .args(["chat", "--fixture"])
            .arg(&replies)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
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

    fn run(&self, replies: &[Value], stdin: &str) -> Output {
        self.run_with(&[], replies.to_vec(), stdin)
    }

    fn transcript(&self, session: &str) -> Vec<Value> {
        let output = self
            .command()
            .args(["transcript", session])
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn text(chunk: &str) -> Value {
    json!({"reply":{"type":"text","chunks":[chunk]}})
}

fn session_ids(output: &Output) -> Vec<String> {
    stderr(output)
        .lines()
        .filter_map(|line| line.strip_prefix("Session "))
        .map(str::to_owned)
        .collect()
}

fn branch_id(output: &Output) -> String {
    stdout(output)
        .lines()
        .find_map(|line| line.trim().strip_prefix("Branch: "))
        .expect("branch id line")
        .trim()
        .to_owned()
}

#[test]
fn reasoning_profile_config_tools_and_skills_slash_commands() {
    let fixture = Fixture::new("model: {default: first}\nplatform_toolsets:\n  cli:\n    - todo\n");
    std::fs::create_dir_all(fixture.root.join("state/skills/demo")).unwrap();
    std::fs::write(
        fixture.root.join("state/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\n# Demo\nStep one.\n",
    )
    .unwrap();
    let output = fixture.run(
        &[],
        "/reasoning\n/reasoning high\n/reasoning\n/reasoning low --global\n/reasoning show\n/reasoning hide\n/reasoning full\n/reasoning bogus\n/profile\n/config\n/config get display.platforms.cli.show_reasoning\n/config path\n/tools list\n/tools disable todo\n/tools bogus\n/toolsets\n/skills list\n/skills inspect demo\n",
    );
    let out = stdout(&output);
    assert!(out.contains("Reasoning effort: medium (default)"), "{out}");
    assert!(out.contains("Reasoning effort set to `high`"), "{out}");
    assert!(out.contains("Reasoning effort: high"), "{out}");
    assert!(
        out.contains("Reasoning effort set to `low` (saved to config)"),
        "{out}"
    );
    assert!(out.contains("Reasoning display: ON"), "{out}");
    assert!(
        out.contains("Reasoning display: OFF (saved to config)"),
        "{out}"
    );
    assert!(
        out.contains("Reasoning detail: full (saved to config)"),
        "{out}"
    );
    assert!(out.contains("Unknown argument: `bogus`"), "{out}");
    assert!(out.contains("Profile: default"), "{out}");
    assert!(out.contains("Home:    "), "{out}");
    assert!(out.contains("Hermes Configuration"), "{out}");
    assert!(out.contains("false"), "{out}");
    assert!(out.contains("config.yaml"), "{out}");
    assert!(out.contains("Built-in toolsets (cli)"), "{out}");
    assert!(out.contains("todo"), "{out}");
    assert!(
        out.contains("Toolset selection saved to config.yaml"),
        "{out}"
    );
    assert!(
        out.contains("Usage: /tools [list|summary|disable|enable] [name...]"),
        "{out}"
    );
    assert!(
        out.contains("Usage: /toolsets") || out.contains("Built-in toolsets (cli)"),
        "{out}"
    );
    assert!(out.contains("demo"), "{out}");
    assert!(out.contains("SKILL.md preview"), "{out}");

    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(fixture.root.join("state/config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["agent"]["reasoning_effort"], "low");
    assert_eq!(
        config["display"]["platforms"]["cli"]["show_reasoning"],
        false
    );
    assert_eq!(config["display"]["reasoning_full"], true);
    // `/tools disable todo` leaves an empty CLI list.
    assert_eq!(config["platform_toolsets"]["cli"], json!([]));
}

#[test]
fn skills_unsupported_commands_still_fail_explicitly() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(&[], "/skills search foo\n/exit\n");
    let err = stderr(&output);
    assert!(err.contains("/skills search foo is not supported"), "{err}");
}

#[test]
fn goal_slash_persists_and_manages_subgoals() {
    let fixture = Fixture::new("{}\n");
    let replies = vec![text("ok")];
    let output = fixture.run(
        &replies,
        "hello\n/goal Build feature\n/goal status\n/goal add tests\n/goal subgoals\n/goal pause\n/goal status\n/goal resume\n/goal clear\n/goal status\n/exit\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("Goal set (20-turn budget): Build feature"),
        "{out}"
    );
    assert!(out.contains("Goal (active"), "{out}");
    assert!(out.contains("Added subgoal 1: tests"), "{out}");
    assert!(out.contains("- 1. tests"), "{out}");
    assert!(out.contains("Goal paused: Build feature"), "{out}");
    assert!(out.contains("Goal (paused"), "{out}");
    assert!(out.contains("Goal resumed: Build feature"), "{out}");
    assert!(out.contains("Goal cleared."), "{out}");
    assert!(out.contains("No active goal"), "{out}");

    // Persistence across resume: set the goal in one process and read it in another.
    let fixture = Fixture::new("{}\n");
    let first = fixture.run(&[text("ok")], "hello\n/goal Persisted goal\n/exit\n");
    let session = session_ids(&first)[0].clone();
    let resumed = fixture.run_with(&["--resume", &session], Vec::new(), "/goal status\n");
    let out = stdout(&resumed);
    assert!(out.contains("Goal (active"), "{out}");
    assert!(out.contains("Persisted goal"), "{out}");
}

#[test]
fn goal_wait_gate_and_contract_slash_commands() {
    let fixture = Fixture::new("{}\n");
    let pid = std::process::id();
    let stdin = format!(
        "hello\n/goal Build feature\n/goal status\n/goal wait {pid} CI green\n/goal status\n/goal unwait\n/goal gate add echo ok\n/goal gate add true\n/goal gate list\n/goal show\n/goal gate remove 1\n/goal gate clear\n/goal clear\n/exit\n"
    );
    let output = fixture.run(&[text("ok")], &stdin);
    let out = stdout(&output);
    assert!(
        out.contains("Goal set (20-turn budget): Build feature"),
        "{out}"
    );
    assert!(
        out.contains(&format!("Goal parked on pid {pid} (CI green)")),
        "{out}"
    );
    assert!(out.contains("Goal (parked"), "{out}");
    assert!(out.contains("Wait barrier cleared"), "{out}");
    assert!(out.contains("Gate added: $ echo ok"), "{out}");
    assert!(out.contains("- 1. $ echo ok"), "{out}");
    assert!(out.contains("Gate removed: $ echo ok"), "{out}");
    assert!(out.contains("Cleared 1 gate."), "{out}");
    // Invalid /goal wait input is refused without touching the goal.
    let output = fixture.run(
        &[text("ok")],
        "hello\n/goal Build feature\n/goal wait nope\n/goal status\n/exit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("must be an integer process id"), "{out}");
    assert!(out.contains("Goal (active"), "{out}");
}

#[test]
fn cron_slash_lists_adds_pauses_and_removes_jobs() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        &[],
        "/cron\n/cron list\n/cron add \"every 2h\" \"check status\"\n/cron list\n/exit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("(._.) No scheduled jobs."), "{out}");
    assert!(out.contains("Scheduled Tasks"), "{out}");
    assert!(out.contains("Created job:"), "{out}");
    assert!(out.contains("Scheduled Jobs:"), "{out}");
    assert!(out.contains("check status"), "{out}");
    let jobs: Value =
        serde_json::from_slice(&std::fs::read(fixture.root.join("state/cron/jobs.json")).unwrap())
            .unwrap();
    let job_id = jobs["jobs"][0]["id"].as_str().unwrap().to_owned();

    let output = fixture.run(
        &[],
        &format!(
            "/cron pause {job_id}\n/cron list\n/cron run {job_id}\n/cron edit {job_id} --prompt \"updated task\"\n/cron list\n/cron rm {job_id}\n/cron list\n/exit\n"
        ),
    );
    let out = stdout(&output);
    assert!(out.contains("Paused job:"), "{out}");
    assert!(out.contains("State: paused"), "{out}");
    assert!(
        out.contains("/cron run is not supported in interactive chat yet"),
        "{out}"
    );
    assert!(out.contains("Updated job:"), "{out}");
    assert!(out.contains("updated task"), "{out}");
    assert!(out.contains("Removed job:"), "{out}");
    assert!(out.contains("(._.) No scheduled jobs."), "{out}");
}

#[test]
fn branch_and_fork_copy_history_and_switch_sessions() {
    let fixture = Fixture::new("{}\n");
    let replies = vec![text("one"), text("two")];
    let output = fixture.run(&replies, "first\nsecond\n/branch Copy\n/history\n/exit\n");
    let out = stdout(&output);
    assert!(
        out.contains("Branched to Copy (2 messages copied)"),
        "{out}"
    );
    assert!(
        out.contains("Use /resume to switch back to the original."),
        "{out}"
    );
    let branch = branch_id(&output);
    let parent = session_ids(&output)[0].clone();
    assert_ne!(branch, parent);
    let branch_messages = fixture.transcript(&branch);
    assert_eq!(branch_messages.len(), 4, "{branch_messages:?}");
    assert_eq!(branch_messages[0]["content"], "first");
    assert_eq!(branch_messages[1]["content"], "one");
    assert_eq!(branch_messages[2]["content"], "second");
    assert_eq!(branch_messages[3]["content"], "two");
    assert_eq!(fixture.transcript(&parent).len(), 4);
    // `/history` after the branch shows the branch's copied history.
    assert!(out.contains("[You #1]\n    first"), "{out}");

    let fixture = Fixture::new("{}\n");
    let output = fixture.run(&[text("one")], "first\n/fork Forked\n/exit\n");
    let out = stdout(&output);
    assert!(
        out.contains("Branched to Forked (1 message copied)"),
        "{out}"
    );
    let branch = branch_id(&output);
    let parent = session_ids(&output)[0].clone();
    assert_eq!(fixture.transcript(&branch).len(), 2);
    assert_eq!(fixture.transcript(&parent).len(), 2);
}

#[test]
fn rewind_and_rewind_fork_cut_history_at_the_selected_prompt() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        &[text("one"), text("two")],
        "first\nsecond\n/rewind 2\n/history\n/exit\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("Rewound to prompt 2 (2 message(s) archived)."),
        "{out}"
    );
    let session = session_ids(&output)[0].clone();
    let messages = fixture.transcript(&session);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["content"], "first");
    assert!(!out.contains("    second"), "{out}");

    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        &[text("one"), text("two")],
        "first\nsecond\n/rewind fork 2\n/exit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("Forked before prompt 2"), "{out}");
    let branch = branch_id(&output);
    let parent = session_ids(&output)[0].clone();
    let child_messages = fixture.transcript(&branch);
    assert_eq!(child_messages.len(), 2, "{child_messages:?}");
    assert_eq!(child_messages[0]["content"], "first");
    assert_eq!(child_messages[1]["content"], "one");
    assert_eq!(fixture.transcript(&parent).len(), 4);

    let fixture = Fixture::new("{}\n");
    let output = fixture.run(&[], "/rewind\n/rewind 9\n/rewind fork nope\n/exit\n");
    let out = stdout(&output);
    assert!(
        out.contains("(._.) No earlier prompts to rewind to."),
        "{out}"
    );
    assert!(out.contains("Usage: /rewind [N | fork N]"), "{out}");
}
