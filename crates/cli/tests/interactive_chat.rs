#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

    fn session(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .find_map(|line| line.strip_prefix("Session "))
            .unwrap()
            .to_owned()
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

    fn grants(&self) -> String {
        let output = self.command().args(["approvals", "list"]).output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    fn written(&self, name: &str) -> bool {
        self.home.join(name).exists()
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn roles(messages: &[Value]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect()
}

fn tool_error(messages: &[Value]) -> Option<String> {
    let result = messages.iter().find(|message| message["role"] == "tool")?;
    let content: Value = serde_json::from_str(result["content"].as_str()?).ok()?;
    content["error"].as_str().map(str::to_owned)
}

#[test]
fn clarify_prompts_on_stdin_and_returns_the_answer() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[
        json!({"reply":{"type":"tool_calls","calls":[{
            "id":"c1","name":"clarify",
            "arguments":{"questions":[{"question":"Pick one","choices":["first","second"]}]}
        }]}}),
        text("thanks"),
    ]);
    let output = fixture.run(&replies, false, "hello\n2\n");
    let out = stdout(&output);
    assert!(out.contains("Pick one"), "{out}");
    assert!(out.contains("second"), "{out}");
    let session = Fixture::session(&output);
    let messages = fixture.transcript(&session);
    let result = messages
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("clarify tool result");
    let content: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["outcome"], "submitted");
    assert_eq!(content["responses"][0]["status"], "answered");
    assert_eq!(content["responses"][0]["user_response"], "second");
}

#[test]
fn model_tool_calls_get_coerced_and_unknown_names_offer_a_suggestion() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[
        json!({"reply":{"type":"tool_calls","calls":[{
            "id":"c1","name":"todo_list",
            "arguments":{"todos":["{\"id\":\"1\",\"content\":\"coerced\",\"status\":\"pending\"}"]}
        }]}}),
        json!({"reply":{"type":"tool_calls","calls":[{
            "id":"c2","name":"list_todo","arguments":{}
        }]}}),
        text("done"),
    ]);
    let output = fixture.run(&replies, false, "hello\n");
    let messages = fixture.transcript(&Fixture::session(&output));
    let tool_results: Vec<Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            serde_json::from_str(message["content"].as_str().unwrap_or_default())
                .unwrap_or_else(|_| json!(message["content"]))
        })
        .collect();
    assert_eq!(tool_results[0]["todos"][0]["id"], "1", "{tool_results:?}");
    assert_eq!(tool_results[0]["todos"][0]["content"], "coerced");
    assert!(
        tool_results[1]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Did you mean `todo_list`?"),
        "{tool_results:?}"
    );
}

#[test]
fn multi_turn_chat_keeps_one_session_and_exits_at_eof() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("first answer"), text("second answer")]);
    let output = fixture.run(&replies, false, "hello\n\nagain\n");
    let out = stdout(&output);
    assert!(out.contains("first answer"), "{out}");
    assert!(out.contains("second answer"), "{out}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let ids: Vec<&str> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("Session "))
        .collect();
    assert_eq!(ids.len(), 2, "{stderr}");
    assert_eq!(ids[0], ids[1]);
    let messages = fixture.transcript(ids[0]);
    assert_eq!(
        roles(&messages),
        ["user", "assistant", "user", "assistant"],
        "{messages:?}"
    );
    assert_eq!(messages[0]["content"], "hello");
    assert_eq!(messages[2]["content"], "again");
}

#[test]
fn exit_and_quit_stop_before_later_input() {
    for command in ["/exit", "/quit", "/EXIT"] {
        let fixture = Fixture::new("{}\n");
        let replies = fixture.replies(&[text("only"), text("never")]);
        let output = fixture.run(&replies, false, &format!("hi\n{command}\nignored\n"));
        let out = stdout(&output);
        assert!(out.contains("only") && !out.contains("never"), "{out}");
        let messages = fixture.transcript(&Fixture::session(&output));
        assert_eq!(roles(&messages), ["user", "assistant"], "{command}");
    }
}

#[test]
fn empty_stdin_exits_cleanly_without_a_session() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[text("unused")]);
    let output = fixture.run(&replies, false, "");
    assert!(stdout(&output).is_empty());
}

#[test]
fn context_command_shows_read_only_estimate_without_calling_model() {
    let fixture = Fixture::new("model: {context_length: 4000}\n");
    let replies = fixture.replies(&[text("unused")]);
    let output = fixture.run(&replies, false, "/ctx\n/quit\n");
    let out = stdout(&output);
    assert!(
        out.contains("Context window estimate"),
        "{out}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(out.contains("Estimated usage by category"), "{out}");
    assert!(out.contains("Conversation"), "{out}");
    assert!(out.contains("4,000"), "{out}");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Session "));
}

#[test]
fn once_approves_a_single_write() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
    let output = fixture.run(&replies, true, "write it\no\n");
    let out = stdout(&output);
    assert!(
        out.contains("DANGEROUS COMMAND: Write workspace file notes.txt"),
        "{out}"
    );
    assert!(
        out.contains("[o]nce  |  [s]ession  |  [a]lways  |  [d]eny"),
        "{out}"
    );
    assert!(out.contains("Allowed once"), "{out}");
    assert!(fixture.written("notes.txt"));
    assert_eq!(fixture.grants(), "");
}

#[test]
fn deny_and_unknown_answers_block_the_write() {
    for answer in ["d", "deny", "", "maybe"] {
        let fixture = Fixture::new("{}\n");
        let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
        let output = fixture.run(&replies, true, &format!("write it\n{answer}\n"));
        assert!(stdout(&output).contains("Denied"), "{answer}");
        assert!(!fixture.written("notes.txt"), "{answer}");
        let messages = fixture.transcript(&Fixture::session(&output));
        assert!(tool_error(&messages).is_some(), "{answer}: {messages:?}");
    }
}

#[test]
fn eof_at_the_prompt_cancels_and_blocks_the_write() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
    let output = fixture.run(&replies, true, "write it\n");
    assert!(stdout(&output).contains("Cancelled"));
    assert!(!fixture.written("notes.txt"));
}

#[test]
fn session_grant_covers_later_turns_without_a_second_prompt() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[
        write_call("w1", "notes.txt"),
        text("one"),
        write_call("w2", "notes.txt"),
        text("two"),
    ]);
    let output = fixture.run(&replies, true, "first\ns\nsecond\n");
    let out = stdout(&output);
    assert_eq!(out.matches("Choice [").count(), 1, "{out}");
    assert!(out.contains("Allowed for this session"), "{out}");
    assert!(out.contains("two"), "{out}");
    assert!(fixture.written("notes.txt"));
    assert_eq!(fixture.grants(), "");
}

#[test]
fn always_persists_a_grant_for_later_sessions() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
    let output = fixture.run(&replies, true, "write it\na\n");
    assert!(stdout(&output).contains("Added to permanent allowlist"));
    assert!(fixture.written("notes.txt"));
    assert_eq!(fixture.grants(), "write_file\tpath:notes.txt\n");

    std::fs::remove_file(fixture.home.join("notes.txt")).unwrap();
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("again")]);
    let output = fixture.run(&replies, true, "write it\n");
    let out = stdout(&output);
    assert!(!out.contains("Choice ["), "{out}");
    assert!(fixture.written("notes.txt"));
}

#[test]
fn unanswered_prompt_times_out_and_blocks_the_write() {
    let fixture = Fixture::new("approvals: {timeout: 1}\n");
    let replies = fixture.replies(&[write_call("w", "notes.txt"), text("done")]);
    let mut child = fixture.chat(&replies, true).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"write it\n").unwrap();
    stdin.flush().unwrap();
    let mut stdout_pipe = child.stdout.take().unwrap();
    let (chunks, received) = std::sync::mpsc::channel::<Vec<u8>>();
    let reader = std::thread::spawn(move || {
        let mut all = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match stdout_pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    all.extend_from_slice(&chunk[..count]);
                    let _ = chunks.send(all.clone());
                }
            }
        }
        all
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut observed = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match received.recv_timeout(remaining) {
            Ok(bytes) => {
                observed = String::from_utf8_lossy(&bytes).into_owned();
                if observed.contains("No answer in 1 second") {
                    break;
                }
            }
            Err(_) => panic!("approval timeout prompt did not time out: {observed}"),
        }
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let stdout_bytes = reader.join().unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let mut stderr_bytes = Vec::new();
    stderr_pipe.read_to_end(&mut stderr_bytes).unwrap();
    let out = String::from_utf8_lossy(&stdout_bytes).into_owned();
    assert!(out.contains("No answer in 1 second"), "{out}");
    assert!(
        out.contains("hermes config set approvals.timeout 3"),
        "{out}"
    );
    assert!(!fixture.written("notes.txt"));
}

#[test]
fn terminal_commands_use_the_same_prompt() {
    let fixture = Fixture::new("{}\n");
    let replies = fixture.replies(&[
        json!({"reply":{"type":"tool_calls","calls":[
            {"id":"t","name":"terminal","arguments":{"command":"rm -rf build"}}
        ]}}),
        text("done"),
    ]);
    let mut command = fixture.chat(&replies, false);
    command
        .args(["--toolset", "terminal", "--workspace"])
        .arg(&fixture.home);
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"clean\nd\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let out = stdout(&output);
    assert!(out.contains("DANGEROUS COMMAND"), "{out}");
    assert!(out.contains("Denied"), "{out}");
}
