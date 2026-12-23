use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use hermes_sqlite::{KanbanActor, KanbanStore, NewTask};
use serde_json::{Value, json};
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

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: fixture\n").unwrap();
    seed_worker(state, "model:\n  default: fixture\n");
    profile
}

/// The assignee's own profile, which the dispatcher runs the worker as.
fn seed_worker(state: &Path, config: &str) {
    let worker = state.join("profiles").join("worker");
    std::fs::create_dir_all(&worker).unwrap();
    std::fs::write(worker.join("config.yaml"), config).unwrap();
}

/// Answer one chat completion per reply and hand back each request body.
fn model_server(replies: Vec<Value>) -> (SocketAddr, Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = channel();
    std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let body = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "request ended early");
                bytes.extend_from_slice(&chunk[..count]);
                let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if bytes.len() >= end + 4 + length {
                    break serde_json::from_slice(&bytes[end + 4..]).unwrap();
                }
            };
            sender.send(body).unwrap();
            let reply = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    (address, receiver)
}

fn tool_call(id: &str, name: &str, arguments: Value) -> Value {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {
        "role": "assistant", "content": null,
        "tool_calls": [{"id": id, "type": "function", "function": {
            "name": name, "arguments": arguments.to_string()}}]}}]})
}

fn true_program() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned())
    }
    #[cfg(not(windows))]
    {
        if Path::new("/usr/bin/true").exists() {
            "/usr/bin/true".to_owned()
        } else {
            "/bin/true".to_owned()
        }
    }
}

#[test]
fn kanban_tick_requires_explicit_opt_in() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["kanban", "tick", "--dry-run"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--enable-dispatcher-tick"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn kanban_tick_claims_and_spawns_worker_then_recovers_stale_with_fake_clock() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    let operator = KanbanActor::operator("operator");
    let task = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "cli dispatch".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let state_arg = state.to_string_lossy().into_owned();
    let worker_program = true_program();
    let output = cli(
        &state,
        &[
            "kanban",
            "tick",
            "--enable-dispatcher-tick",
            "--now",
            "1000",
            "--claim-ttl-seconds",
            "10",
            "--worker-program",
            &worker_program,
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["spawned"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["spawned"][0][0], task.id);
    let running = store.task_for_dispatch("default", &task.id).unwrap();
    assert_eq!(running.status, "running");

    // Expired claim is reclaimed by a later fake-clock tick; with dry-run we only observe the reclaim.
    let output = cli(
        &state,
        &[
            "kanban",
            "tick",
            "--enable-dispatcher-tick",
            "--now",
            "1010",
            "--claim-ttl-seconds",
            "10",
            "--dry-run",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["reclaimed"][0], task.id, "{report}");
    assert_eq!(report["planned"][0][0], task.id, "{report}");

    // Bounded daemon with fake clock runs exactly max_iterations passes.
    let output = cli(
        &state,
        &[
            "kanban",
            "daemon",
            "--enable-dispatcher-daemon",
            "--now",
            "2000",
            "--interval-seconds",
            "10",
            "--max-iterations",
            "2",
            "--dry-run",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let reports: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(reports.as_array().unwrap().len(), 2, "{reports}");
    let _ = state_arg;
}

/// The real launcher and binary: the worker must run as its assignee, reach the task's scratch
/// workspace (which lives inside Hermes state) and be able to finish the card.
#[test]
fn dispatched_worker_runs_as_its_assignee_edits_a_file_and_completes_the_card() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    let task = store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            NewTask {
                title: "write the report".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let report = profile
        .join("kanban/workspaces")
        .join(&task.id)
        .join("report.txt");
    let (address, requests) = model_server(vec![
        tool_call(
            "w",
            "write_file",
            json!({"path": "report.txt", "content": "worker output\n"}),
        ),
        tool_call(
            "k",
            "kanban_complete",
            json!({"summary": "report written", "metadata": {"artifacts": [report]}}),
        ),
        json!({"choices": [{"finish_reason": "stop",
            "message": {"role": "assistant", "content": "worker finished"}}]}),
    ]);
    let python = ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    });
    // The assignee's MCP servers belong to the worker too (skipped where Python is missing).
    let mcp = python.as_ref().map_or_else(String::new, |python| {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
        format!(
            "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n",
            json!(python),
            json!(script)
        )
    });
    seed_worker(
        &state,
        &format!(
            "model:\n  default: assignee-model\n  base_url: http://{address}/v1\napprovals:\n  single_query_mode: approve\n{mcp}"
        ),
    );

    let output = cli(
        &state,
        &["kanban", "tick", "--enable-dispatcher-tick", "--json"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let log = profile.join(format!("kanban/logs/{}.log", task.id));
    let read_log = || std::fs::read_to_string(&log).unwrap_or_default();

    let next = |what: &str| {
        requests
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or_else(|error| panic!("{what}: {error}; worker log: {}", read_log()))
    };
    let first = next("first model request");
    assert_eq!(first["model"], "assignee-model");
    let offered: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    for name in ["write_file", "terminal", "kanban_complete"] {
        assert!(offered.contains(&name), "{name} missing from {offered:?}");
    }
    assert!(!offered.contains(&"clarify"), "{offered:?}");
    assert_eq!(
        offered.contains(&"mcp__fake__echo"),
        python.is_some(),
        "{offered:?}"
    );
    let written = next("request after write_file");
    let result = written["messages"].as_array().unwrap().last().unwrap();
    assert!(
        !result["content"].as_str().unwrap().contains("\"error\""),
        "{result}"
    );
    next("request after kanban_complete");

    let started = Instant::now();
    while !read_log().contains("worker finished") {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "worker log: {}",
            read_log()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let done = store.task_for_dispatch("default", &task.id).unwrap();
    assert_eq!(done.status, "done", "worker log: {}", read_log());
}

#[test]
fn unknown_assignee_profile_is_a_recorded_spawn_failure() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            NewTask {
                title: "nobody home".to_owned(),
                assignee: "ghost".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap();
    let output = cli(
        &state,
        &["kanban", "tick", "--enable-dispatcher-tick", "--json"],
    );
    let report: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert!(report["spawned"].as_array().unwrap().is_empty(), "{report}");
    assert!(
        report["failed_spawns"][0][1]
            .as_str()
            .unwrap()
            .contains("profile ghost is unavailable"),
        "{report}"
    );
}

/// The scratch exception covers only the worker's own recorded task directory.
#[test]
fn worker_environment_does_not_open_other_state_directories() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    let task = store
        .create_task(
            "default",
            &KanbanActor::operator("operator"),
            NewTask {
                title: "scoped".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    store.resolve_task_workspace("default", &task.id).unwrap();
    let sibling = profile.join("kanban/workspaces/another-task");
    std::fs::create_dir_all(&sibling).unwrap();
    for target in [&profile, &sibling] {
        let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
            .arg("--state-dir")
            .arg(&state)
            .args(["chat", "-q", "hi", "--toolset", "file", "--workspace"])
            .arg(target)
            .env("HERMES_KANBAN_TASK", &task.id)
            .env("HERMES_KANBAN_DB", profile.join("kanban.db"))
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains("open tool workspace"),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn kanban_daemon_requires_explicit_flag_and_bounded_iterations() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["kanban", "daemon", "--max-iterations", "1"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--enable-dispatcher-daemon"),
        "{}",
        stderr(&output)
    );
    let output = cli(
        &state,
        &[
            "kanban",
            "daemon",
            "--enable-dispatcher-daemon",
            "--max-iterations",
            "0",
        ],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("at least 1"),
        "{}",
        stderr(&output)
    );
}
