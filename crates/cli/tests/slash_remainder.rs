#![forbid(unsafe_code)]

//! Remaining slash-command coverage: `/model` reasoning/refresh/runtime/picker/built-in
//! providers, `/status` egress, `/context all`, `/save` metadata/redaction, numbered `/resume`
//! and `/compress here|focus|--preview`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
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

    fn replies(&self, replies: &[Value]) -> PathBuf {
        let path = self.root.join("replies.json");
        std::fs::write(&path, Value::Array(replies.to_vec()).to_string()).unwrap();
        path
    }

    fn run(&self, replies: &[Value], stdin: &str) -> Output {
        let replies = self.replies(replies);
        let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", &self.home)
            .env_remove("HERMES_YOLO_MODE")
            .arg("--state-dir")
            .arg(self.root.join("state"))
            .args(["chat", "--fixture"])
            .arg(&replies)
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

    fn sessions(output: &Output) -> Vec<String> {
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter_map(|line| line.strip_prefix("Session "))
            .map(str::to_owned)
            .collect()
    }

    fn transcript(&self, session: &str) -> Vec<Value> {
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .env("HOME", &self.home)
            .arg("--state-dir")
            .arg(self.root.join("state"))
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

fn text(chunk: &str) -> Value {
    json!({"reply":{"type":"text","chunks":[chunk]}})
}

struct Seen {
    headers: String,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

fn server(count: usize) -> (SocketAddr, JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..count {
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
                    Err(error) => panic!("expected request {}: {error}", seen.len() + 1),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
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
                let n = stream.read(&mut chunk).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&chunk[..n]);
            }
            seen.push(Seen {
                headers: head,
                body: serde_json::from_slice(&bytes[header_end..]).unwrap(),
            });
            let body = json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}]})
                .to_string();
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

fn chat_command(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "loopback-key")
        .arg("--state-dir")
        .arg(state)
        .arg("chat");
    command
}

fn run_loopback(state: &Path, stdin: &str) -> Output {
    let mut child = chat_command(state)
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && !stderr.contains("Error:"),
        "{stderr}"
    );
    output
}

fn profile_state(name: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("state")).unwrap();
    let _ = name;
    dir
}

#[test]
fn model_reasoning_applies_during_global_and_once_and_restores() {
    let (base, task) = server(4);
    let state = profile_state("reasoning");
    std::fs::write(
        state.path().join("state/config.yaml"),
        format!("model:\n  default: first\n  base_url: http://{base}/v1\n"),
    )
    .unwrap();
    let output = run_loopback(
        &state.path().join("state"),
        "/model second --reasoning high\none\n/status\n/model third --reasoning low --global\ntwo\n/model fourth --reasoning minimal --once\nthree\nfour\n",
    );
    let seen = task.join().unwrap();
    let efforts: Vec<&str> = seen
        .iter()
        .map(|seen| seen.body["reasoning_effort"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(efforts, ["high", "low", "minimal", "low"]);
    assert_eq!(seen[0].body["model"], "second");
    assert_eq!(seen[1].body["model"], "third");
    assert_eq!(seen[2].body["model"], "fourth");
    assert_eq!(seen[3].body["model"], "third");
    let out = stdout(&output);
    assert!(out.contains("Reasoning effort: high"), "{out}");
    assert!(
        out.contains("Reasoning effort: low (saved to config)"),
        "{out}"
    );
    assert!(out.contains("Reasoning: high"), "{out}");
    let config = std::fs::read_to_string(state.path().join("state/config.yaml")).unwrap();
    assert!(config.contains("default: third"), "{config}");
    assert!(config.contains("reasoning_effort: low"), "{config}");
}

#[test]
fn model_picker_selects_a_custom_provider_and_builtin_provider_names_route() {
    let (alt, task) = server(1);
    let state = profile_state("picker");
    std::fs::write(
        state.path().join("state/config.yaml"),
        format!(
            "model:\n  default: first\n  base_url: http://127.0.0.1:9/v1\ncustom_providers:\n  - name: alt\n    base_url: http://{alt}/v1\n    api_key: alt-secret-key\n    model: m2\n"
        ),
    )
    .unwrap();
    let output = run_loopback(&state.path().join("state"), "/model\n1\nhello\n");
    let seen = task.join().unwrap();
    assert_eq!(seen[0].body["model"], "m2");
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer alt-secret-key")
    );
    let out = stdout(&output);
    assert!(out.contains("Model picker"), "{out}");
    assert!(out.contains("alt") && out.contains("m2"), "{out}");
    assert!(out.contains("Model switched: m2"), "{out}");

    let (deepseek, task) = server(1);
    let state = profile_state("builtin");
    std::fs::write(
        state.path().join("state/config.yaml"),
        "model:\n  default: first\n  base_url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(
        state.path().join("state/.env"),
        format!("DEEPSEEK_API_KEY=deep-key\nDEEPSEEK_BASE_URL=http://{deepseek}/v1\n"),
    )
    .unwrap();
    let output = run_loopback(
        &state.path().join("state"),
        "/model deepseek-chat --provider deepseek\nhello\n",
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].body["model"], "deepseek-chat");
    assert_eq!(seen[0].header("authorization"), Some("Bearer deep-key"));
    assert!(stdout(&output).contains("Provider: deepseek"));
}

#[test]
fn model_runtime_option_and_refresh() {
    let fixture = Fixture::new("model: {default: first, openai_runtime: auto}\n");
    let output = fixture.run(
        &[],
        "/model --runtime\n/model --runtime bogus\n/model --runtime auto\n/model --refresh\n",
    );
    let out = stdout(&output);
    assert!(out.contains("openai_runtime: auto"), "{out}");
    assert!(out.contains("codex CLI:"), "{out}");
    assert!(
        out.contains("❌ Unknown runtime 'bogus'. Use one of: auto, codex_app_server, on, off"),
        "{out}"
    );
    assert!(out.contains("openai_runtime already set to auto"), "{out}");
    assert!(
        out.contains("Cleared model picker cache. Refreshing..."),
        "{out}"
    );

    let fixture = Fixture::new("model: {default: first, openai_runtime: codex_app_server}\n");
    let output = fixture.run(&[], "/model --runtime off\n");
    let out = stdout(&output);
    assert!(
        out.contains("openai_runtime: codex_app_server → auto"),
        "{out}"
    );
    assert!(
        out.contains("OpenAI/Codex turns will use the default Hermes runtime."),
        "{out}"
    );
    let config = std::fs::read_to_string(fixture.root.join("state/config.yaml")).unwrap();
    assert!(config.contains("openai_runtime: auto"), "{config}");
}

#[cfg(unix)]
#[test]
fn model_runtime_enable_checks_codex_binary_and_persists() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new("model:\n  default: first\n");
    let bin = fixture.root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let codex = bin.join("codex");
    std::fs::write(&codex, "#!/bin/sh\necho 0.130.0\n").unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HOME", &fixture.home)
        .env("PATH", path)
        .arg("--state-dir")
        .arg(fixture.root.join("state"))
        .args(["chat", "--fixture"])
        .arg(fixture.replies(&[]))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/model --runtime on\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let out = stdout(&output);
    assert!(out.contains("codex CLI: 0.130.0"), "{out}");
    assert!(out.contains("Effective on next session"), "{out}");
    let config = std::fs::read_to_string(fixture.root.join("state/config.yaml")).unwrap();
    assert!(
        config.contains("openai_runtime: codex_app_server"),
        "{config}"
    );
}

#[test]
fn status_reports_egress_section_only_when_enabled_or_set_up() {
    let fixture = Fixture::new("{}\n");
    let out = stdout(&fixture.run(&[], "/status\n"));
    assert!(!out.contains("Egress proxy status"), "{out}");

    let fixture = Fixture::new("proxy:\n  enabled: true\n");
    let proxy = fixture.root.join("state/proxy");
    std::fs::create_dir_all(&proxy).unwrap();
    std::fs::write(proxy.join("proxy.yaml"), "proxy: {}\n").unwrap();
    std::fs::write(proxy.join("ca.crt"), "ca").unwrap();
    std::fs::write(
        proxy.join("mappings.json"),
        r#"{"tokens":[{"proxy_token":"sk-proj-1234567890abcdef","env_name":"OPENAI_API_KEY","upstream_hosts":["api.openai.com"]}]}"#,
    )
    .unwrap();
    std::fs::write(
        fixture.root.join("state/.env"),
        "AWS_ACCESS_KEY_ID=aws-secret\n",
    )
    .unwrap();
    let out = stdout(&fixture.run(&[], "/status\n"));
    assert!(out.contains("Egress proxy status"), "{out}");
    assert!(out.contains("Enabled: yes"), "{out}");
    assert!(out.contains("Tunnel port: 9090"), "{out}");
    assert!(out.contains("Process: (stopped)"), "{out}");
    assert!(
        out.contains("  - OPENAI_API_KEY: sk-p...cdef (api.openai.com)"),
        "{out}"
    );
    assert!(
        out.contains("Uncovered providers") && out.contains("AWS_ACCESS_KEY_ID"),
        "{out}"
    );
    assert!(out.contains("Next: run `hermes egress start`"), "{out}");
}

#[test]
fn context_all_lists_skill_and_toolset_costs() {
    let fixture = Fixture::new("model: {context_length: 4000}\n");
    let skill_dir = fixture.root.join("state/skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\n# Demo\n\nUse the demo workflow.\n",
    )
    .unwrap();
    let out = stdout(&fixture.run(&[], "/context\n/context all\n"));
    assert!(
        out.contains("Use /context all for per-skill and per-toolset costs."),
        "{out}"
    );
    assert!(
        out.contains("Toolsets by schema cost (largest first)"),
        "{out}"
    );
    assert!(out.contains("skills"), "{out}");
    assert!(
        out.contains("Skills by cost (index = always-on; SKILL.md = cost when loaded)"),
        "{out}"
    );
    assert!(out.contains("demo") && out.contains("index ~"), "{out}");
}

#[test]
fn save_writes_full_metadata_and_force_redacts_every_field() {
    let token = "1234567890:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAh";
    let fixture = Fixture::new("{}\n");
    let json_path = fixture.root.join("saved.json");
    let md_path = fixture.root.join("saved.md");
    let html_path = fixture.root.join("saved.html");
    let input = format!(
        "/title setup {token}\nhello use {token}\n/save json {} redact\n/save md {} redact\n/save html {} redact\n",
        json_path.display(),
        md_path.display(),
        html_path.display()
    );
    let output = fixture.run(&[text("ok")], &input);
    let out = stdout(&output);
    assert!(out.contains("Conversation saved to"), "{out}");
    assert!(
        out.contains("Resume the live session with: hermes --resume"),
        "{out}"
    );
    let saved: Value = serde_json::from_slice(&std::fs::read(&json_path).unwrap()).unwrap();
    let session = Fixture::sessions(&output)[0].clone();
    assert_eq!(saved["id"], session);
    assert_eq!(saved["message_count"], 2);
    assert!(saved.get("started_at").is_some_and(Value::is_number));
    assert!(saved.get("timings").is_some());
    assert_eq!(saved["timings"]["source"], "message_timestamps");
    assert_eq!(saved["timings"]["role_counts"]["user"], 1);
    assert_eq!(saved["timings"]["role_counts"]["assistant"], 1);
    let serialized = saved.to_string();
    assert!(!serialized.contains(token), "{serialized}");
    let md = std::fs::read_to_string(md_path).unwrap();
    assert!(md.contains("- Session ID:"), "{md}");
    assert!(md.contains("- Started:"), "{md}");
    assert!(md.contains("hello use"), "{md}");
    assert!(!md.contains(token), "{md}");
    let html = std::fs::read_to_string(html_path).unwrap();
    assert!(html.starts_with("<!doctype html>"), "{html}");
    assert!(!html.contains(token), "{html}");
}

#[test]
fn resume_picker_lists_sessions_and_bare_number_switches() {
    let fixture = Fixture::new("{}\n");
    let created = fixture.run(&[text("stored answer")], "target question\n/exit\n");
    let target = Fixture::sessions(&created)[0].clone();

    let continuation = json!({
        "expected_messages": [
            {"role":"user", "content":"target question"},
            {"role":"assistant", "content":"stored answer"},
            {"role":"user", "content":"continue target"}
        ],
        "reply": {"type":"text", "chunks":["continued target"]}
    });
    let output = fixture.run(
        std::slice::from_ref(&continuation),
        "/resume\n1\ncontinue target\n/exit\n",
    );
    let out = stdout(&output);
    assert!(out.contains("Recent sessions:"), "{out}");
    assert!(out.contains(&target), "{out}");
    assert!(
        out.contains("Use /resume <number>, /resume <session id>"),
        "{out}"
    );
    assert!(out.contains(&format!("Resumed session {target}.")), "{out}");
    assert_eq!(Fixture::sessions(&output), std::slice::from_ref(&target));
    assert_eq!(fixture.transcript(&target).len(), 4);

    let out = stdout(&fixture.run(&[], "/resume 9\n/exit\n"));
    assert!(out.contains("Resume index 9 is out of range."), "{out}");
    assert!(
        out.contains("Use /resume with no arguments to see available sessions."),
        "{out}"
    );
}

#[test]
fn compress_here_and_preview_preserve_the_tail_without_model_on_preview() {
    let fixture = Fixture::new(
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1, protect_last_n: 1}\n",
    );
    let long = "lorem ipsum dolor sit amet ".repeat(85);
    let mut replies: Vec<Value> = (0..4).map(|n| text(&format!("answer {n}"))).collect();
    replies.push(json!({"summary": "## Goal\nPARTIAL SUMMARY"}));
    let input: String = (0..4).map(|n| format!("question {n} {long}\n")).collect();
    let output = fixture.run(
        &replies,
        &format!("{input}/compress here 2 --preview\n/compress here 2\n"),
    );
    let out = stdout(&output);
    assert!(out.contains("Preview — no changes made."), "{out}");
    assert!(out.contains("Would compress 4 of 8 message(s)"), "{out}");
    assert!(
        out.contains("Boundary: keeping the last 2 exchange(s) (4 message(s)) verbatim."),
        "{out}"
    );
    assert!(
        out.contains(
            "🗜️  Summarizing up to here: 8 messages, keeping last 2 exchange(s) verbatim..."
        ),
        "{out}"
    );
    assert!(out.contains("Compressed: 8 → "), "{out}");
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
    assert!(payload.contains("PARTIAL SUMMARY"), "{payload}");
    assert!(
        payload.contains("question 2") && payload.contains("answer 3"),
        "{payload}"
    );
    assert!(payload.contains("question 1"), "{payload}");
    assert!(!payload.contains("question 0"));
}

#[test]
fn compress_focus_and_preview_report_the_topic() {
    let fixture = Fixture::new(
        "model: {context_length: 4000}\ncompression: {protect_first_n: 1, protect_last_n: 1}\n",
    );
    let long = "lorem ipsum dolor sit amet ".repeat(85);
    let mut replies: Vec<Value> = (0..4).map(|n| text(&format!("answer {n}"))).collect();
    replies.push(json!({"summary": "## Goal\nFOCUS SUMMARY"}));
    let input: String = (0..4).map(|n| format!("question {n} {long}\n")).collect();
    let output = fixture.run(
        &replies,
        &format!("{input}/compress auth --preview\n/compress auth\n"),
    );
    let out = stdout(&output);
    assert!(out.contains("Focus topic: \"auth\""), "{out}");
    assert!(
        out.contains("Compressing 8 messages, focus: \"auth\"..."),
        "{out}"
    );
    assert!(out.contains("Compressed: 8 → "), "{out}");
    let session = Fixture::sessions(&output)[0].clone();
    let payload: String = fixture
        .database()
        .query_row(
            "SELECT payload FROM compactions WHERE session_id = ?1",
            [&session],
            |row| row.get(0),
        )
        .unwrap();
    assert!(payload.contains("FOCUS SUMMARY"), "{payload}");
}
