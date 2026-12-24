#![forbid(unsafe_code)]

//! Interactive CLI automation drivers: `/loop`, `/heartbeat`, idle wakeups, the production
//! `auxiliary.goal_judge` route, `/goal draft`, gate status and goal auto-continuation, against
//! loopback HTTP servers and scripted main-model fixtures only.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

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

    fn run(&self, replies: Vec<Value>, stdin: &str) -> Output {
        self.run_with(&[], replies, stdin)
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

fn session_id(output: &Output) -> String {
    stderr(output)
        .lines()
        .find_map(|line| line.strip_prefix("Session "))
        .expect("session id line")
        .trim()
        .to_owned()
}

fn completion(content: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":content}}]})
}

/// Answer one connection per scripted HTTP 200 JSON body and return each request body.
fn server(replies: Vec<Value>) -> (SocketAddr, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(20) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!(
                        "expected request {} from the auxiliary provider: {error}",
                        seen.len() + 1
                    ),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            seen.push(serde_json::from_slice(&bytes[header_end..]).unwrap());
            let body = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (address, task)
}

fn judge_config(address: SocketAddr) -> String {
    format!(
        "auxiliary:\n  goal_judge:\n    provider: custom\n    model: judge-model\n    base_url: http://{address}/v1\n    timeout: 10\n"
    )
}

#[test]
fn loop_slash_fires_idle_wakeup_and_completes_the_times_cap() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        vec![text("checked the queue")],
        "/loop 5m check the queue --times 1\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("Loop set (every 5m): check the queue"),
        "{out}"
    );
    assert!(out.contains("↻ /loop wakeup #1 firing…"), "{out}");
    assert!(out.contains("✓ Loop finished — ran 1/1 times."), "{out}");
    let session = session_id(&output);
    let messages = fixture.transcript(&session);
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("[/loop wakeup #1"),
        "{messages:?}"
    );
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "checked the queue");
}

#[test]
fn loop_slash_controls_and_goal_deferral_note() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        vec![text("ok")],
        "hello\n/goal Finish the port\n/loop 5m check CI --later\n/loop status\n/loop pause\n/loop resume\n/loop stop\n/goal clear\n/exit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("Loop set (every 5m): check CI"), "{out}");
    assert!(
        out.contains("an active /goal is driving this session — loop wakeups defer"),
        "{out}"
    );
    assert!(out.contains("↻ Loop (active, every 5m"), "{out}");
    assert!(out.contains("⏸ Loop paused: check CI"), "{out}");
    assert!(out.contains("▶ Loop resumed (every 5m): check CI"), "{out}");
    assert!(out.contains("✓ Loop stopped."), "{out}");
    assert!(out.contains("Goal cleared."), "{out}");
}

#[test]
fn heartbeat_slash_controls_durable_state_and_idle_driver_fires_due_tick() {
    let fixture = Fixture::new("{}\n");
    let output = fixture.run(
        vec![text("ok")],
        "hello\n/heartbeat every 10m check the queue\n/heartbeat status\n/heartbeat pause\n/heartbeat status\n/heartbeat resume\n/heartbeat stop\n/heartbeat status\n/exit\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("Heartbeat set (every 10m): check the queue"),
        "{out}"
    );
    assert!(out.contains("Heartbeat (every 10m"), "{out}");
    assert!(out.contains("Heartbeat paused: check the queue"), "{out}");
    assert!(out.contains("Heartbeat resumed (every 10m)"), "{out}");
    assert!(out.contains("✓ Heartbeat stopped."), "{out}");
    assert!(out.contains("No heartbeat."), "{out}");
    let session = session_id(&output);

    // Seed a due heartbeat row for the same session and let the CLI idle driver fire it on resume.
    let row = json!({
        "prompt": "check the queue",
        "interval_seconds": 600,
        "status": "active",
        "created_at": 1.0,
        "last_fired_at": 0.0,
        "fire_count": 0,
    });
    hermes_sqlite::state_meta_set_sync(
        &fixture.root.join("state"),
        &format!("heartbeat:{session}"),
        &row.to_string(),
    )
    .unwrap();
    let resumed = fixture.run_with(&["--resume", &session], vec![text("heartbeat checked")], "");
    let out = stdout(&resumed);
    assert!(out.contains("♥ heartbeat #1 firing…"), "{out}");
    let messages = fixture.transcript(&session);
    let last_user = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap();
    assert!(
        last_user["content"]
            .as_str()
            .unwrap()
            .contains("Heartbeat — recurring instruction"),
        "{last_user}"
    );
    let last_assistant = messages.last().unwrap();
    assert_eq!(last_assistant["content"], "heartbeat checked");
}

#[test]
fn goal_auto_continuation_uses_auxiliary_judge_runs_gates_and_prints_status() {
    let (address, task) = server(vec![
        completion(r#"{"verdict":"continue","reason":"one more step"}"#),
        completion(r#"{"verdict":"done","reason":"verified"}"#),
    ]);
    let fixture = Fixture::new(&judge_config(address));
    let output = fixture.run(
        vec![text("step one"), text("all done")],
        "/goal Finish the feature\n/goal gate add echo ok\nwork on it\n/goal gate list\n/goal status\n/exit\n",
    );
    let out = stdout(&output);
    assert!(
        out.contains("Goal set (20-turn budget): Finish the feature"),
        "{out}"
    );
    assert!(
        out.contains("After each turn, a judge model checks if the goal is done."),
        "{out}"
    );
    assert!(
        out.contains("↻ Continuing toward goal (1/20): one more step"),
        "{out}"
    );
    assert!(out.contains("✓ Goal achieved: verified"), "{out}");
    assert!(out.contains("- 1. $ echo ok ✓ passing"), "{out}");
    assert!(out.contains("Goal done"), "{out}");

    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0]["model"], "judge-model");
    assert!(
        seen[0].to_string().contains("Finish the feature"),
        "{}",
        seen[0]
    );
    assert!(seen[0].to_string().contains("step one"));
    assert!(seen[1].to_string().contains("all done"));

    let session = session_id(&output);
    let messages = fixture.transcript(&session);
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
    let continuation = messages[2]["content"].as_str().unwrap();
    assert!(
        continuation.contains("[Continuing toward your standing goal]"),
        "{continuation}"
    );
    assert!(
        continuation.contains("Finish the feature"),
        "{continuation}"
    );
    assert_eq!(messages[3]["content"], "all done");
}

#[test]
fn goal_draft_uses_the_auxiliary_route_and_persists_the_contract() {
    let (address, task) = server(vec![completion(
        r#"{"outcome":"API shipped","verification":"cargo test passes","constraints":"no unsafe","boundaries":"crates/","stop_when":"blocked"}"#,
    )]);
    let fixture = Fixture::new(&judge_config(address));
    let output = fixture.run(Vec::new(), "/goal draft ship the API\n/goal show\n/exit\n");
    let out = stdout(&output);
    assert!(
        out.contains("Goal set (20-turn budget): ship the API"),
        "{out}"
    );
    assert!(out.contains("Drafted completion contract:"), "{out}");
    assert!(out.contains("- Outcome: API shipped"), "{out}");
    assert!(out.contains("- Verification: cargo test passes"), "{out}");
    let seen = task.join().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["model"], "judge-model");
    assert!(seen[0].to_string().contains("Objective:\\nship the API"));
}
