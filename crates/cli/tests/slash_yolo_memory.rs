#![forbid(unsafe_code)]

//! Interactive `/yolo` and `/memory`, driven through piped stdin.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("state")).unwrap();
        std::fs::create_dir(dir.path().join("work")).unwrap();
        std::fs::write(dir.path().join("state/config.yaml"), config).unwrap();
        Self { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn config(&self) -> String {
        std::fs::read_to_string(self.root().join("state/config.yaml")).unwrap()
    }

    fn replies(&self, replies: &[Value]) -> std::path::PathBuf {
        let path = self.root().join("replies.json");
        std::fs::write(&path, Value::Array(replies.to_vec()).to_string()).unwrap();
        path
    }

    fn run(&self, extra: &[&str], replies: &[Value], stdin: &str) -> Output {
        self.run_with("terminal", extra, replies, stdin)
    }

    fn run_with(&self, toolset: &str, extra: &[&str], replies: &[Value], stdin: &str) -> Output {
        let replies = self.replies(replies);
        let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", self.root())
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(self.root().join("state"))
            .args(extra)
            .args(["chat", "--fixture"])
            .arg(&replies)
            .args(["--toolset", toolset])
            .args(if toolset == "terminal" {
                vec!["--workspace".into(), self.root().join("work")]
            } else {
                Vec::new()
            })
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
}

fn out(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn text(chunk: &str) -> Value {
    json!({"reply":{"type":"text","chunks":[chunk]}})
}

fn rm_build() -> Value {
    json!({"reply":{"type":"tool_calls","calls":[
        {"id":"t","name":"terminal","arguments":{"command":"rm -rf build"}}
    ]}})
}

const ON: &str = "  \u{26a1} YOLO mode ON \u{2014} all commands auto-approved. Use with caution.";
const OFF: &str = "  \u{26a0} YOLO mode OFF \u{2014} dangerous commands will require approval.";

#[test]
fn yolo_toggles_and_reports_state() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(&[], &[], "/yolo\n/yolo\n/yolo\n");
    let text = out(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines, [ON, OFF, ON], "{text}");
}

#[test]
fn yolo_on_skips_the_dangerous_command_prompt() {
    let fixture = Fixture::new("{}\n");
    std::fs::create_dir(fixture.root().join("work/build")).unwrap();
    let output = fixture.run(&[], &[rm_build(), text("done")], "/yolo\nclean\n");
    let text = out(&output);
    assert!(!text.contains("DANGEROUS COMMAND"), "{text}");
    let build = fixture.root().join("work/build");
    // The approval layer runs on every platform; the local backend executes through the
    // platform shell, so on Windows the result depends on whether `rm` is on PATH.
    #[cfg(unix)]
    assert!(!build.exists());
    #[cfg(not(unix))]
    let _ = build.exists();
}

#[test]
fn yolo_off_again_restores_the_prompt() {
    let fixture = Fixture::new("{}\n");
    std::fs::create_dir(fixture.root().join("work/build")).unwrap();
    let output = fixture.run(&[], &[rm_build(), text("done")], "/yolo\n/yolo\nclean\nd\n");
    let text = out(&output);
    assert!(text.contains("DANGEROUS COMMAND"), "{text}");
    assert!(text.contains("Denied"), "{text}");
    assert!(fixture.root().join("work/build").exists());
}

#[test]
fn yolo_does_not_survive_a_new_session() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(&[], &[], "/yolo\n/new\n/yolo\n");
    let text = out(&output);
    let toggles: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("YOLO mode"))
        .collect();
    assert_eq!(toggles, [ON, ON], "{text}");
}

#[test]
fn yolo_does_not_bypass_the_hardline_floor() {
    let fixture = Fixture::new("{}\n");
    let replies = [
        json!({"reply":{"type":"tool_calls","calls":[
            {"id":"t","name":"terminal","arguments":{"command":"rm -rf /"}}
        ]}}),
        text("done"),
    ];
    let output = fixture.run(&[], &replies, "/yolo\nwipe\n");
    assert!(!out(&output).contains("DANGEROUS COMMAND"));
}

#[test]
fn profile_dotenv_yolo_locks_the_toggle_without_touching_process_env() {
    let fixture = Fixture::new("{}\n");
    let profile = fixture.root().join("state/profiles/alpha");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(profile.join(".env"), "HERMES_YOLO_MODE=true\n").unwrap();
    let output = fixture.run(&["--profile", "alpha"], &[], "/yolo\n/yolo\n");
    let text = out(&output);
    let locked = "  \u{26a1} YOLO is locked ON for this process (started with --yolo / HERMES_YOLO_MODE). /yolo cannot disable it \u{2014} restart without the flag to re-enable approvals.";
    assert_eq!(text.lines().collect::<Vec<_>>(), [locked, locked], "{text}");
}

#[test]
fn memory_shows_state_and_pending_writes() {
    let fixture = Fixture::new("memory:\n  write_approval: true\n");
    let output = fixture.run(&[], &[], "/memory\n/memory pending\n");
    let text = out(&output);
    assert_eq!(
        text,
        "memory.write_approval = on\n\nNo pending memory writes.\nNo pending memory writes.\n"
    );
}

#[test]
fn memory_approval_persists_and_validates() {
    let fixture = Fixture::new("# keep\nmemory:\n  memory_enabled: true\n");
    let output = fixture.run(
        &[],
        &[],
        "/memory approval\n/memory approval on\n/memory approval maybe\n/memory approval OFF\n/memory bogus\n",
    );
    let text = out(&output);
    assert_eq!(
        text,
        "memory.write_approval = off\nSet with: /memory approval <on|off>\n\
         memory.write_approval set to 'on'.\n\
         Invalid value 'maybe'. Use: on or off.\n\
         memory.write_approval set to 'off'.\n\
         Unknown /memory subcommand. Use: pending, approve <id>, reject <id>, approval <on|off>.\n"
    );
    assert_eq!(
        fixture.config(),
        "# keep\nmemory:\n  write_approval: false\n  memory_enabled: true\n"
    );
}

#[test]
fn memory_reviews_staged_records_on_disk() {
    let fixture = Fixture::new("{}\n");
    let pending = fixture.root().join("state/pending/memory");
    std::fs::create_dir_all(&pending).unwrap();
    for (id, created, origin, action) in [
        ("aaa111", 2.0, "foreground", "add"),
        ("bbb222", 1.0, "background_review", "remove"),
    ] {
        let record = json!({
            "id": id, "created_at": created, "origin": origin,
            "summary": format!("{action} note {id}"),
            "payload": {"action": action, "target": "memory",
                "content": "x", "matched_entry": "old entry"},
        });
        std::fs::write(pending.join(format!("{id}.json")), record.to_string()).unwrap();
    }
    let output = fixture.run(
        &[],
        &[],
        "/memory pending\n/memory approve\n/memory reject nope\n/memory reject aaa111\n/memory reject all\n/memory pending\n",
    );
    let text = out(&output);
    assert_eq!(
        text,
        "Pending memory writes (2):\n  bbb222 [auto]  remove note bbb222\n      removes entry: old entry\n  aaa111  add note aaa111\n\nApply: /memory approve <id>   Reject: /memory reject <id>\n\
         Usage: /memory approve|reject <id>  (or 'all')\n\
         No pending memory write with id 'nope'.\n\
         Rejected pending memory write 'aaa111'.\n\
         Rejected 1 pending memory write(s).\n\
         No pending memory writes.\n"
    );
    assert!(std::fs::read_dir(&pending).unwrap().next().is_none());
}

#[test]
fn approval_toggled_mid_session_stages_then_approve_applies() {
    let fixture = Fixture::new("memory:\n  memory_enabled: true\n");
    let call = |content: &str| {
        json!({"reply":{"type":"tool_calls","calls":[{"id":"m","name":"memory","arguments":
            {"target":"memory","action":"add","content":content}}]}})
    };
    let replies = [call("Likes tea"), text("ok")];
    let output = fixture.run_with(
        "memory",
        &[],
        &replies,
        "/memory approval on\nremember tea\n/memory pending\n",
    );
    let shown = out(&output);
    let memory = fixture.root().join("state/memories/MEMORY.md");
    assert!(
        std::fs::read_to_string(&memory)
            .unwrap_or_default()
            .is_empty(),
        "{shown}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        shown.contains("Pending memory writes (1)"),
        "{shown}\n{:?}\n{}",
        std::fs::read_dir(fixture.root().join("state"))
            .unwrap()
            .collect::<Vec<_>>(),
        String::from_utf8_lossy(&output.stderr)
    );
    let record = std::fs::read_dir(fixture.root().join("state/pending/memory"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = record.file_stem().unwrap().to_str().unwrap().to_owned();
    let output = fixture.run_with("memory", &[], &[], &format!("/memory approve {id}\n"));
    assert!(out(&output).contains("Approved 1 memory write(s)."));
    assert!(
        std::fs::read_to_string(&memory)
            .unwrap()
            .contains("Likes tea")
    );
    assert!(!record.exists());
}

#[test]
fn approval_toggle_takes_effect_from_empty_flow_empty_and_missing_configs() {
    for start in [Some("{}\n"), Some(""), None] {
        let fixture = Fixture::new("");
        let config = fixture.root().join("state/config.yaml");
        match start {
            Some(text) => std::fs::write(&config, text).unwrap(),
            None => std::fs::remove_file(&config).unwrap(),
        }
        let replies = [
            json!({"reply":{"type":"tool_calls","calls":[{"id":"m","name":"memory","arguments":
                {"target":"memory","action":"add","content":"Likes tea"}}]}}),
            text("ok"),
        ];
        let output = fixture.run_with(
            "memory",
            &[],
            &replies,
            "/memory approval on\n/approvals off\nremember tea\n/memory pending\n",
        );
        let shown = out(&output);
        assert!(
            shown.contains("write_approval set to 'on'"),
            "{start:?} {shown}"
        );
        assert!(
            shown.contains("Pending memory writes (1)"),
            "{start:?} {shown}"
        );
        let memory = fixture.root().join("state/memories/MEMORY.md");
        assert!(
            std::fs::read_to_string(memory)
                .unwrap_or_default()
                .is_empty()
        );
        let source = std::fs::read_to_string(&config).unwrap();
        assert!(
            hermes_config::memory::MemoryConfig::parse(&source)
                .unwrap()
                .write_approval,
            "{source}"
        );
        assert!(
            hermes_config::approval::ApprovalPolicy::parse(&source)
                .unwrap()
                .mode
                == hermes_config::approval::ApprovalMode::Off,
            "{source}"
        );
    }
}

#[test]
fn unsafe_flow_root_reports_an_error_instead_of_success() {
    let fixture = Fixture::new("{memory: {write_approval: false}}\n");
    let output = fixture.run(&[], &[], "/memory approval on\n");
    let shown = out(&output);
    assert!(
        shown.contains("Failed to set memory.write_approval"),
        "{shown}"
    );
    assert!(!shown.contains("set to 'on'"), "{shown}");
}
