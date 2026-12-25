#![forbid(unsafe_code)]

//! Interactive `hermes chat` slash commands, driven through piped stdin.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
}

fn write_call(id: &str, path: &str) -> Value {
    json!({"reply":{"type":"tool_calls","calls":[
        {"id":id,"name":"write_file","arguments":{"path":path,"content":"x"}}
    ]}})
}

fn text(chunk: &str) -> Value {
    json!({"reply":{"type":"text","chunks":[chunk]}})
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

    fn chat(&self, replies: &Path, with_tools: bool) -> Command {
        let mut command = self.command();
        command
            .args(["chat", "--fixture"])
            .arg(replies)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if with_tools {
            command
                .args(["--toolset", "file", "--workspace"])
                .arg(&self.home);
        }
        command
    }

    fn run(&self, replies: &Path, with_tools: bool, stdin: &str) -> Output {
        let mut child = self.chat(replies, with_tools).spawn().unwrap();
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

    fn sessions(output: &Output) -> Vec<String> {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter_map(|line| line.strip_prefix("Session "))
            .map(str::to_owned)
            .collect()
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

    fn database(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("state/sessions.sqlite3")).unwrap()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn unported_slash_commands_are_not_sent_to_the_model() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("ok")]);
    let output = fixture.run(&replies, false, "/handoff telegram\n/plan demo\nreal\n");
    let err = stderr(&output);
    assert!(err.contains("/handoff is not supported"), "{err}");
    assert!(err.contains("/plan is not supported"), "{err}");
    let messages = fixture.transcript(&Fixture::sessions(&output)[0]);
    assert_eq!(messages[0]["content"], "real");
    assert_eq!(messages.len(), 2);
}

#[test]
fn unknown_commands_get_upstream_hints_and_prefixes_expand() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("ok")]);
    let output = fixture.run(
        &replies,
        false,
        "/modle\n/zzzzzz\n/sethome\n/hel usage\nreal\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains(
            "Unknown command /modle \u{2014} nothing was sent. Did you mean /model?\nType /help for the full list."
        ),
        "{out}"
    );
    assert!(
        out.contains("Unknown command /zzzzzz \u{2014} nothing was sent.\nType /help"),
        "{out}"
    );
    assert!(
        out.contains(
            "/sethome runs in messaging chats (Telegram, Discord, Slack, \u{2026}), not in the CLI \u{2014} nothing was sent."
        ),
        "{out}"
    );
    // `/hel` is a unique prefix of `/help`, which then filters on `usage`.
    assert!(out.contains("Filtered by 'usage'"), "{out}");
    assert_eq!(fixture.transcript(&Fixture::sessions(&output)[0]).len(), 2);
}

#[test]
fn help_lists_the_ported_commands_in_upstream_layout() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("unused")]);
    let out = stdout(&fixture.run(&replies, false, "/help\n"));
    assert!(out.contains(&format!("+{}+", "-".repeat(55))), "{out}");
    assert!(
        out.contains(&format!("|{:^55}|", "(^_^)? Available Commands")),
        "{out}"
    );
    assert!(
        out.contains("\u{2500}\u{2500} Session \u{2500}\u{2500}"),
        "{out}"
    );
    assert!(
        out.contains(
            "    /new            - Start a new session (fresh session ID + history) (usage: /new [name])"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "/resume         - Resume an existing session by exact ID (usage: /resume <session-id>)"
        ),
        "{out}"
    );
    assert!(
        out.contains(
            "    /reset          - Start a new session (fresh session ID + history) (alias for /new)"
        ),
        "{out}"
    );
    assert!(
        out.contains("\u{2500}\u{2500} Context \u{2500}\u{2500}"),
        "{out}"
    );
    assert!(
        out.contains("\u{2500}\u{2500} Exit \u{2500}\u{2500}"),
        "{out}"
    );
    assert!(out.contains("/exit"), "{out}");
    assert!(out.contains("/version"), "{out}");
    // Commands this port now runs are advertised, including aliases.
    assert!(out.contains("/branch"), "{out}");
    assert!(out.contains("/fork"), "{out}");
    assert!(out.contains("/rewind"), "{out}");
    assert!(out.contains("/reasoning"), "{out}");
    assert!(out.contains("/profile"), "{out}");
    assert!(out.contains("/config"), "{out}");
    assert!(out.contains("/tools"), "{out}");
    assert!(out.contains("/toolsets"), "{out}");
    assert!(out.contains("/goal"), "{out}");
    assert!(out.contains("/cron"), "{out}");
    // Commands this port does not run are not advertised.
    assert!(!out.contains("/handoff"), "{out}");
    assert!(out.contains("/retry") && out.contains("/undo"), "{out}");
    let out = stdout(&fixture.run(&replies, false, "/help skills\n/help compact\n"));
    assert!(out.contains("No skill commands installed."), "{out}");
    assert!(out.contains("/compact"), "{out}");
    assert!(!out.contains("/new"), "{out}");
}

#[test]
fn version_command_reports_native_rust_application_info() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("ok")]);
    let output = fixture.run(&replies, false, "/version\n/v\nreal\n");
    let out = stdout(&output);
    let version = format!(
        "Hermes Agent v{} (Rust {}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    assert_eq!(out.matches(&version).count(), 2, "{out}");
    let messages = fixture.transcript(&Fixture::sessions(&output)[0]);
    assert_eq!(messages[0]["content"], "real");
    assert_eq!(
        messages.len(),
        2,
        "version command reached the model: {messages:?}"
    );
}

#[test]
fn save_exports_only_when_invoked_and_does_not_overwrite() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("hello back")]);
    let destination = fixture.root.join("saved.json");
    let command = format!(
        "/save json {}\n/save json {}\n",
        destination.display(),
        destination.display()
    );
    let output = fixture.run(&replies, false, &format!("hello\n{command}"));
    assert!(
        stdout(&output).contains("Conversation saved to"),
        "stdout={} stderr={}",
        stdout(&output),
        stderr(&output)
    );
    let messages = fixture.transcript(&Fixture::sessions(&output)[0]);
    let saved: Value = serde_json::from_slice(&std::fs::read(&destination).unwrap()).unwrap();
    assert_eq!(saved["messages"], json!(messages));
    assert_eq!(saved["id"], Fixture::sessions(&output)[0]);
    assert!(stdout(&output).contains("Could not save conversation"));
    assert_eq!(fixture.transcript(&Fixture::sessions(&output)[0]), messages);
}

#[test]
fn save_without_a_name_uses_the_selected_profile_root() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("hello back")]);
    let output = fixture.run(&replies, false, "hello\n/save md\n");
    let session = Fixture::sessions(&output)[0].clone();
    let exported = fixture
        .root
        .join("state/sessions/saved")
        .join(format!("hermes_session_{session}.md"));
    let text = std::fs::read_to_string(exported).unwrap();
    assert!(text.contains("# Hermes conversation"));
    assert!(text.contains("hello back"));
}

#[test]
fn new_and_reset_start_a_fresh_session_with_empty_history() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("one"), text("two"), text("three")]);
    let output = fixture.run(
        &replies,
        false,
        "first\n/new\nsecond\n/reset now\nthird\n/history\n",
    );
    let out = stdout(&output);
    assert_eq!(
        out.matches("(^_^)v New session started!").count(),
        2,
        "{out}"
    );
    let ids = Fixture::sessions(&output);
    assert_eq!(ids.len(), 3, "{}", stderr(&output));
    assert!(ids[0] != ids[1] && ids[1] != ids[2], "{ids:?}");
    for (id, content) in ids.iter().zip(["first", "second", "third"]) {
        let messages = fixture.transcript(id);
        assert_eq!(messages.len(), 2, "{id}");
        assert_eq!(messages[0]["content"], content);
    }
    // The history shown is the new session's, not the first one's.
    assert!(out.contains("[You #1]\n    third"), "{out}");
    assert!(!out.contains("    first"), "{out}");
}

#[test]
fn resume_exact_id_switches_to_existing_history() {
    let fixture = Fixture::new("{}\n");
    let created = fixture.replies(&[text("stored answer")]);
    let target_output = fixture.run(&created, false, "target question\n/exit\n");
    let target_id = Fixture::sessions(&target_output)[0].clone();

    let continuation = json!({
        "expected_messages": [
            {"role":"user", "content":"target question"},
            {"role":"assistant", "content":"stored answer"},
            {"role":"user", "content":"continue target"}
        ],
        "reply": {"type":"text", "chunks":["continued target"]}
    });
    let replies = fixture.replies(&[continuation]);
    let output = fixture.run(
        &replies,
        false,
        &format!("/resume {target_id}\ncontinue target\n/exit\n"),
    );
    let out = stdout(&output);
    assert!(
        out.contains(&format!("Resumed session {target_id}.")),
        "{out}"
    );
    assert!(out.contains("continued target"), "{out}");
    assert_eq!(Fixture::sessions(&output), std::slice::from_ref(&target_id));
    assert_eq!(fixture.transcript(&target_id).len(), 4);
}

#[test]
fn resume_resolves_an_exact_session_title() {
    let fixture = Fixture::new("{}\n");
    let target_replies = fixture.replies(&[text("stored answer")]);
    let target_output = fixture.run(
        &target_replies,
        false,
        "target question\n/title Project notes\n/exit\n",
    );
    let target_id = Fixture::sessions(&target_output)[0].clone();

    let continuation = json!({
        "expected_messages": [
            {"role":"user", "content":"target question"},
            {"role":"assistant", "content":"stored answer"},
            {"role":"user", "content":"continue target"}
        ],
        "reply": {"type":"text", "chunks":["continued by title"]}
    });
    let replies = fixture.replies(&[continuation]);
    let output = fixture.run(
        &replies,
        false,
        "/resume Project notes\ncontinue target\n/exit\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains(&format!("Resumed session {target_id}.")),
        "{out}"
    );
    assert!(out.contains("continued by title"), "{out}");
    assert_eq!(Fixture::sessions(&output), [target_id]);
}

#[test]
fn resume_resolves_a_unique_session_id_prefix() {
    let fixture = Fixture::new("{}\n");
    let target_replies = fixture.replies(&[text("stored answer")]);
    let target_output = fixture.run(&target_replies, false, "target question\n/exit\n");
    let target_id = Fixture::sessions(&target_output)[0].clone();

    let continuation = json!({
        "expected_messages": [
            {"role":"user", "content":"target question"},
            {"role":"assistant", "content":"stored answer"},
            {"role":"user", "content":"continue target"}
        ],
        "reply": {"type":"text", "chunks":["continued by prefix"]}
    });
    let replies = fixture.replies(&[continuation]);
    let prefix = &target_id[..target_id.len() - 2];
    let output = fixture.run(
        &replies,
        false,
        &format!("/resume {prefix}\ncontinue target\n/exit\n"),
    );
    let out = stdout(&output);
    assert!(
        out.contains(&format!("Resumed session {target_id}.")),
        "{out}"
    );
    assert!(out.contains("continued by prefix"), "{out}");
    assert_eq!(Fixture::sessions(&output), [target_id]);
}

#[test]
fn missing_or_locked_resume_target_keeps_current_session_and_creates_no_target() {
    let fixture = Fixture::new("{}\n");
    let missing_replies = fixture.replies(&[json!({
        "expected_messages": [{"role":"user", "content":"keep this session"}],
        "reply": {"type":"text", "chunks":["still here"]}
    })]);
    let missing_output = fixture.run(
        &missing_replies,
        false,
        "/resume never-created-id\nkeep this session\n/exit\n",
    );
    let missing_text = stdout(&missing_output);
    assert!(
        missing_text.contains("No session 'never-created-id'."),
        "{missing_text}"
    );
    let current = Fixture::sessions(&missing_output)[0].clone();
    assert_eq!(
        fixture.transcript(&current)[0]["content"],
        "keep this session"
    );
    let has_missing: bool = fixture
        .database()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM session_metadata WHERE session_id = 'never-created-id')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!has_missing);

    let target_replies = fixture.replies(&[text("locked target")]);
    let target_output = fixture.run(&target_replies, false, "target lock\n/exit\n");
    let target_id = Fixture::sessions(&target_output)[0].clone();
    let idle = fixture.replies(&[]);
    let mut holder = fixture
        .chat(&idle, false)
        .arg("--resume")
        .arg(&target_id)
        .spawn()
        .unwrap();
    let mut holder_stdin = holder.stdin.take().unwrap();
    let mut holder_stdout = BufReader::new(holder.stdout.take().unwrap());
    holder_stdin.write_all(b"/title\n").unwrap();
    let mut line = String::new();
    while !line.contains("Session ID:") {
        line.clear();
        assert_ne!(
            holder_stdout.read_line(&mut line).unwrap(),
            0,
            "holder exited before session lock was acquired"
        );
    }

    let still_current = fixture.replies(&[json!({
        "expected_messages": [{"role":"user", "content":"remain on current"}],
        "reply": {"type":"text", "chunks":["current preserved"]}
    })]);
    let switched = fixture.run(
        &still_current,
        false,
        &format!("/resume {target_id}\nremain on current\n/exit\n"),
    );
    let switched_text = stdout(&switched);
    assert!(
        switched_text.contains("Could not resume session"),
        "{switched_text}"
    );
    let current = Fixture::sessions(&switched)[0].clone();
    assert_ne!(current, target_id);
    assert_eq!(
        fixture.transcript(&current)[0]["content"],
        "remain on current"
    );

    holder_stdin.write_all(b"/exit\n").unwrap();
    drop(holder_stdin);
    let status = holder.wait().unwrap();
    assert!(status.success());
}

#[test]
fn resume_clears_workspace_read_baselines_from_the_previous_session() {
    let fixture = Fixture::new("approvals: {mode: off}\n");
    std::fs::write(fixture.home.join("notes.txt"), "private old read\n").unwrap();
    let target_replies = fixture.replies(&[text("target stored")]);
    let target_output = fixture.run(&target_replies, false, "target session\n/exit\n");
    let target_id = Fixture::sessions(&target_output)[0].clone();

    let replies = fixture.replies(&[
        json!({"reply":{"type":"tool_calls","calls":[
            {"id":"read-old","name":"read_file","arguments":{"path":"notes.txt"}}
        ]}}),
        text("read complete"),
        write_call("write-new", "notes.txt"),
        text("write attempted"),
    ]);
    let output = fixture.run(
        &replies,
        true,
        &format!("read notes\n/resume {target_id}\nwrite notes\n/exit\n"),
    );
    assert!(stdout(&output).contains(&format!("Resumed session {target_id}.")));
    assert_eq!(
        std::fs::read_to_string(fixture.home.join("notes.txt")).unwrap(),
        "private old read\n"
    );
}

#[test]
fn title_can_be_set_before_first_turn_and_is_sanitized_and_unique() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("answer"), text("second answer")]);
    let output = fixture.run(
        &replies,
        false,
        "/title   A\u{200b}   useful\n/title\nhello\n/new\n/title A useful\n/title A second title\nsecond turn\n",
    );
    let out = stdout(&output);
    assert!(out.contains("Session title queued: A useful"), "{out}");
    assert!(out.contains("Session title applied: A useful"), "{out}");
    assert!(out.contains("Title (pending): A useful"), "{out}");
    assert!(out.contains("already in use by session"), "{out}");
    let ids = Fixture::sessions(&output);
    assert_eq!(ids.len(), 2);
    let title: String = fixture
        .database()
        .query_row(
            "SELECT title FROM session_metadata WHERE session_id = ?1",
            [&ids[0]],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title, "A useful");
    let second_title: String = fixture
        .database()
        .query_row(
            "SELECT title FROM session_metadata WHERE session_id = ?1",
            [&ids[1]],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(second_title, "A second title");
}

#[test]
fn new_and_reset_accept_sanitized_session_titles_and_skip_tokens() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("first answer"), text("second answer")]);
    let output = fixture.run(
        &replies,
        false,
        "/new --yes Sprint\u{200b} planning\nfirst\n/reset NOW Roadmap plan\nsecond\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("New session started: Sprint planning"),
        "{out}"
    );
    assert!(out.contains("New session started: Roadmap plan"), "{out}");
    assert!(
        out.contains("Session title applied: Sprint planning"),
        "{out}"
    );
    assert!(out.contains("Session title applied: Roadmap plan"), "{out}");
    let ids = Fixture::sessions(&output);
    assert_eq!(ids.len(), 2);
    let titles: Vec<String> = ids
        .iter()
        .map(|id| {
            fixture
                .database()
                .query_row(
                    "SELECT title FROM session_metadata WHERE session_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap()
        })
        .collect();
    assert_eq!(titles, ["Sprint planning", "Roadmap plan"]);
}

#[test]
fn new_title_conflict_or_validation_failure_starts_untitled() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("one"), text("two"), text("three")]);
    let too_long = "x".repeat(101);
    let input = format!("/title Used\none\n/new Used\ntwo\n/new {too_long}\nthree\n");
    let output = fixture.run(&replies, false, &input);
    let out = stdout(&output);
    assert!(
        out.contains("already in use by session") && out.contains("session started untitled."),
        "{out}"
    );
    assert!(
        out.contains("Title rejected: Title too long (101 chars, max 100)"),
        "{out}"
    );
    assert_eq!(out.matches("New session started!").count(), 2, "{out}");
    let ids = Fixture::sessions(&output);
    assert_eq!(ids.len(), 3);
    let title_count: i64 = fixture
        .database()
        .query_row(
            "SELECT COUNT(*) FROM session_metadata WHERE title IS NOT NULL AND title != ''",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(title_count, 1);
}

#[test]
fn new_resets_session_approval_grants() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[
        write_call("w1", "notes.txt"),
        text("one"),
        write_call("w2", "notes.txt"),
        text("two"),
    ]);
    let output = fixture.run(&replies, true, "first\ns\n/new\nsecond\no\n");
    let out = stdout(&output);
    assert_eq!(out.matches("Choice [").count(), 2, "{out}");
}

#[test]
fn clear_starts_a_new_session_and_prints_the_fresh_start_line() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("one"), text("two")]);
    let output = fixture.run(&replies, false, "first\n/clear\nsecond\n");
    let out = stdout(&output);
    assert!(
        out.contains(
            "  \u{2728} (\u{25d5}\u{203f}\u{25d5})\u{2728} Fresh start! Screen cleared and conversation reset.\n"
        ),
        "{out}"
    );
    let ids = Fixture::sessions(&output);
    assert_eq!(ids.len(), 2);
    assert!(ids[0] != ids[1]);
}

#[test]
fn history_shows_turns_and_hidden_tool_messages() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
    let output = fixture.run(&replies, true, "/history\nwrite it\no\n/history\n");
    let out = stdout(&output);
    assert!(out.contains("(._.) No conversation history yet."), "{out}");
    assert!(
        out.contains(&format!(
            "+{0}+\n|{1}(^_^) Conversation History{1}|\n+{0}+",
            "-".repeat(50),
            " ".repeat(12)
        )),
        "{out}"
    );
    assert!(out.contains("\n  [You #1]\n    write it\n"), "{out}");
    assert!(
        out.contains("\n  [Hermes #2]\n    (requested 1 tool call)\n"),
        "{out}"
    );
    assert!(
        out.contains("\n  [Tools]\n    (1 tool message hidden)\n"),
        "{out}"
    );
    assert!(out.contains("\n  [Hermes #3]\n    done\n"), "{out}");
}

#[test]
fn usage_reports_durable_session_totals() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("answer")]);
    let early = stdout(&fixture.run(&replies, false, "/usage\n/usage reset\n"));
    assert!(
        early.contains("(._.) No active agent -- send a message first."),
        "{early}"
    );
    assert!(
        early.contains("Unknown /usage subcommand: reset. Try /usage or /usage reset [--force]."),
        "{early}"
    );
    let none = stdout(&fixture.run(&replies, false, "hi\n/usage\n"));
    assert!(
        none.contains("(._.) No API calls made yet in this session."),
        "{none}"
    );

    // Fixture models report no usage, so seed the counters while the session is open.
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("answer")]);
    let mut child = fixture.chat(&replies, false).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"hi\n").unwrap();
    stdin.flush().unwrap();
    let session: String = loop {
        std::thread::sleep(Duration::from_millis(100));
        let found = fixture.database().query_row(
            "SELECT session_id FROM messages WHERE payload LIKE '%answer%' ORDER BY sequence DESC LIMIT 1",
            [],
            |row| row.get(0),
        );
        if let Ok(id) = found {
            break id;
        }
    };
    fixture
        .database()
        .execute(
            "INSERT INTO session_metadata (session_id, input_tokens, output_tokens, \
             cache_read_tokens, cache_write_tokens, reasoning_tokens, api_call_count, model) \
             VALUES (?1, 1200, 345, 50, 5, 7, 3, 'test-model') \
             ON CONFLICT(session_id) DO UPDATE SET input_tokens = 1200, output_tokens = 345, \
             cache_read_tokens = 50, cache_write_tokens = 5, reasoning_tokens = 7, \
             api_call_count = 3, model = 'test-model'",
            [&session],
        )
        .unwrap();
    stdin.write_all(b"/usage\n").unwrap();
    drop(stdin);
    let out = stdout(&child.wait_with_output().unwrap());
    for expected in [
        "  \u{1f4ca} Session Token Usage\n",
        "  Model:                     test-model\n",
        "  Input tokens:                   1,200\n",
        "  Output tokens:                    345\n",
        "  \u{21b3} Reasoning (subset):               7\n",
        "  Prompt tokens (total):          1,255\n",
        "  Completion tokens:                345\n",
        "  Total tokens:                   1,600\n",
        "  API calls:                          3\n",
        "  Current context:  ~",
        "  Messages:         2\n",
    ] {
        assert!(out.contains(expected), "{expected:?} missing from\n{out}");
    }
}

#[test]
fn compress_summarizes_history_and_reports_the_result() {
    let fixture = Fixture::new(
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1, protect_last_n: 1}\n",
    );
    let long = "lorem ipsum dolor sit amet ".repeat(85);
    let mut replies: Vec<Value> = (0..4).map(|n| text(&format!("answer {n}"))).collect();
    replies.push(json!({"summary": "## Goal\nSCRIPTED SUMMARY"}));
    let replies = fixture.replies(&replies);
    let input: String = (0..4).map(|n| format!("question {n} {long}\n")).collect();
    let output = fixture.run(&replies, false, &format!("/compress\n{input}/compress\n"));
    let out = stdout(&output);
    assert!(
        out.contains("(._.) Not enough conversation to compress (need at least 4 messages)."),
        "{out}"
    );
    assert!(
        out.contains("\u{1f5dc}\u{fe0f}  Compressing 8 messages..."),
        "{out}"
    );
    assert!(out.contains("  \u{2705} Compressed: 8 \u{2192} "), "{out}");
    assert!(out.contains("     Approx request size: ~"), "{out}");
    let session = Fixture::sessions(&output)[0].clone();
    let (covered, payload): (i64, String) = fixture
        .database()
        .query_row(
            "SELECT covered, payload FROM compactions WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(covered, 8);
    assert!(payload.contains("SCRIPTED SUMMARY"), "{payload}");
    // Stored rows stay.
    assert_eq!(fixture.transcript(&session).len(), 8);
}

#[test]
fn model_and_approvals_show_the_current_settings() {
    let fixture = Fixture::new("approvals: {mode: off}\n");
    let replies = fixture.replies(&[text("unused")]);
    let output = fixture.run(
        &replies,
        false,
        "/model\n/approvals\n/approvals bogus\n/approvals smart\n",
    );
    let out = stdout(&output);
    assert!(out.contains("  Current model: (scripted fixture)"), "{out}");
    assert!(
        out.contains("  Approval mode: off (persistent profile setting)."),
        "{out}"
    );
    assert!(
        out.contains("  Usage: /approvals [manual|smart|off]"),
        "{out}"
    );
    assert!(
        out.contains("  Approval mode: smart (persistent profile setting)."),
        "{out}"
    );
}

#[test]
fn quit_delete_removes_the_session_and_other_arguments_keep_it_open() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("one"), text("two")]);
    let output = fixture.run(
        &replies,
        false,
        "hi\n/quit bogus\nmore\n/exit --delete\nignored\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains(
            "  \u{2717} Unknown argument: bogus. Use /exit --delete to also remove session history."
        ),
        "{out}"
    );
    let session = Fixture::sessions(&output)[0].clone();
    let gone = fixture
        .command()
        .args(["transcript", &session])
        .output()
        .unwrap();
    assert!(!gone.status.success(), "the deleted session must be gone");

    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("one")]);
    let output = fixture.run(&replies, false, "hi\n/quit\n");
    assert_eq!(
        fixture.transcript(&Fixture::sessions(&output)[0]).len(),
        2,
        "a plain /quit keeps the session"
    );
}

#[test]
fn undo_backs_up_a_turn_and_the_conversation_continues() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("a1"), text("a2"), text("a3")]);
    let output = fixture.run(
        &replies,
        false,
        "/undo\n/retry\nfirst\nsecond\n/undo\nthird\n/undo 9\n/undo x\n",
    );
    let out = stdout(&output);
    for expected in [
        "(._.) No messages to undo.",
        "(._.) No messages to retry.",
        "(^_^)b Undid 1 turn (2 message(s)). Backed up to: \"second\"",
        "  2 message(s) remaining in history.",
        "(^_^)b Undid 2 turns (4 message(s)). Backed up to: \"first\"",
        "Invalid count \"x\" \u{2014} use /undo or /undo N.",
    ] {
        assert!(out.contains(expected), "{expected:?} missing from\n{out}");
    }
    let session = Fixture::sessions(&output)[0].clone();
    // Everything was undone; the rows stay soft-deleted for audit.
    assert!(fixture.transcript(&session).is_empty());
    let (active, total): (i64, i64) = fixture
        .database()
        .query_row(
            "SELECT COALESCE(SUM(active), 0), COUNT(*) FROM messages WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((active, total), (0, 6));
    let (count, rewinds): (i64, i64) = fixture
        .database()
        .query_row(
            "SELECT message_count, rewind_count FROM session_metadata WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, rewinds), (0, 2));
}

#[test]
fn undo_then_a_new_message_continues_from_the_rewound_history() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("a1"), text("a2"), text("a3")]);
    let output = fixture.run(&replies, false, "one\ntwo\n/undo\nthree\n");
    let session = Fixture::sessions(&output)[0].clone();
    let messages = fixture.transcript(&session);
    let contents: Vec<&str> = messages
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents, ["one", "a1", "three", "a3"]);
}

#[test]
fn retry_resends_the_last_user_message() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("bad"), text("good")]);
    let output = fixture.run(&replies, false, "hello there\n/retry\n");
    let out = stdout(&output);
    assert!(out.contains("(^_^)b Retrying: \"hello there\""), "{out}");
    let session = Fixture::sessions(&output)[0].clone();
    let messages = fixture.transcript(&session);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["content"], "hello there");
    assert_eq!(messages[1]["content"], "good");
}

#[test]
fn undo_across_a_compaction_boundary_is_refused_with_its_text() {
    let fixture = Fixture::new(
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1, protect_last_n: 1}\n",
    );
    let long = "lorem ipsum dolor sit amet ".repeat(85);
    let mut replies: Vec<Value> = (0..4).map(|n| text(&format!("answer {n}"))).collect();
    replies.push(json!({"summary": "## Goal\nSCRIPTED SUMMARY"}));
    replies.push(text("answer after"));
    let replies = fixture.replies(&replies);
    let input: String = (0..4).map(|n| format!("question {n} {long}\n")).collect();
    let output = fixture.run(
        &replies,
        false,
        &format!("{input}/compress\nafter compaction\n/undo\n/undo\n/retry\n"),
    );
    let out = stdout(&output);
    assert!(
        out.contains("(^_^)b Undid 1 turn (2 message(s)). Backed up to: \"after compaction\""),
        "{out}"
    );
    assert!(
        out.contains("(x_x) Undo failed; history was not changed: target user message is no longer in session history"),
        "{out}"
    );
    assert!(
        out.contains("(x_x) Retry rewind failed; history was not changed: target user message is no longer in session history"),
        "{out}"
    );
    let session = Fixture::sessions(&output)[0].clone();
    assert_eq!(fixture.transcript(&session).len(), 8);
    let covered: i64 = fixture
        .database()
        .query_row(
            "SELECT covered FROM compactions WHERE session_id = ?1",
            [&session],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(covered, 8);
}

#[test]
fn backup_slash_snapshots_list_restore_prune_and_reject_traversal() {
    let fixture = Fixture::new("model:\n  default: live\n");
    let snapshot_id = "20260101-000000-test";
    let snapshot = fixture.root.join("state/state-snapshots").join(snapshot_id);
    std::fs::create_dir_all(&snapshot).unwrap();
    let snapshot_config = "model:\n  default: snap\n";
    std::fs::write(snapshot.join("config.yaml"), snapshot_config).unwrap();
    std::fs::write(
        snapshot.join("manifest.json"),
        json!({
            "id": snapshot_id,
            "file_count": 1,
            "total_size": snapshot_config.len(),
            "files": {"config.yaml": snapshot_config.len()},
            "label": "test"
        })
        .to_string(),
    )
    .unwrap();
    let replies = fixture.replies(&[text("unused")]);
    let output = fixture.run(
        &replies,
        false,
        "/backup snapshot list\n/backup snapshot restore ../outside\n/backup snapshot restore 1\n/backup snapshot create after-restore\n/backup snapshot prune 1\n/quit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("State snapshots ("), "{out}");
    assert!(out.contains(snapshot_id), "{out}");
    assert!(out.contains("Snapshot not found: ../outside"), "{out}");
    assert!(
        out.contains(&format!("Restored state from: {snapshot_id}")),
        "{out}"
    );
    assert!(out.contains("Restart recommended"), "{out}");
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("state/config.yaml")).unwrap(),
        snapshot_config
    );
    assert!(out.contains("Snapshot created:"), "{out}");
    assert!(
        out.contains("Pruned 1 old snapshot(s) (keeping 1)."),
        "{out}"
    );
    let remaining: Vec<_> = std::fs::read_dir(fixture.root.join("state/state-snapshots"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .collect();
    assert_eq!(remaining.len(), 1);
}
