#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

fn read_request(socket: &std::net::TcpStream) -> Value {
    let mut reader = BufReader::new(socket);
    let headers: Vec<_> = (&mut reader)
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    let length = headers
        .iter()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn serve(responses: Vec<Value>) -> (String, thread::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            requests.push(read_request(&socket));
            let body = response.to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (base, handle)
}

fn answer() -> Value {
    json!({"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]})
}

fn cli(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "k")
        .arg("--state-dir")
        .arg(home)
        .args(args);
    command.output().unwrap()
}

fn chat_model(home: &Path, base: &str, model: &str, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "k")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", "Hi", "--model", model, "--base-url", base])
        .args(["--api-mode", "chat_completions", "--json"])
        .args(extra);
    command.output().unwrap()
}

fn chat(home: &Path, base: &str, extra: &[&str]) -> Output {
    chat_model(home, base, "test", extra)
}

fn system(request: &Value) -> String {
    request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn db(home: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(home.join("sessions.sqlite3")).unwrap()
}

fn only_session(home: &Path) -> String {
    db(home)
        .query_row("SELECT session_id FROM session_metadata", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn stored_prompt(home: &Path, id: &str) -> Option<String> {
    db(home)
        .query_row(
            "SELECT system_prompt FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

fn stored_pin(home: &Path, id: &str) -> Option<Value> {
    let raw: Option<String> = db(home)
        .query_row(
            "SELECT tool_names FROM session_metadata WHERE session_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    raw.and_then(|text| serde_json::from_str(&text).ok())
}

fn seed(home: &Path) {
    std::fs::write(home.join("SOUL.md"), "PERSONA_ONE\n").unwrap();
    std::fs::create_dir_all(home.join("memories")).unwrap();
    std::fs::write(home.join("memories/MEMORY.md"), "Fact A").unwrap();
    std::fs::write(
        home.join("config.yaml"),
        "memory:\n  user_profile_enabled: false\n",
    )
    .unwrap();
}

#[test]
fn refresh_records_an_epoch_and_keeps_stored_prompts() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    assert!(chat(home.path(), &base, &[]).status.success());
    server.join().unwrap();
    let first = only_session(home.path());
    // A second session makes the profile-wide count two.
    let (base, server) = serve(vec![answer()]);
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "k")
        .arg("--state-dir")
        .arg(home.path())
        .args([
            "chat",
            "-q",
            "Second",
            "--model",
            "test",
            "--base-url",
            &base,
        ])
        .args(["--api-mode", "chat_completions", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    server.join().unwrap();
    let first_prompt = stored_prompt(home.path(), &first).unwrap();
    assert!(first_prompt.starts_with("PERSONA_ONE"));

    let output = cli(home.path(), &["sessions", "refresh-prompts", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("\"epoch\": 1, \"session_id\": null, \"sessions\": 2"),
        "{text}"
    );
    assert_eq!(stored_prompt(home.path(), &first), Some(first_prompt));
    let again = cli(home.path(), &["sessions", "refresh-prompts", "--json"]);
    let payload: Value = serde_json::from_slice(&again.stdout).unwrap();
    assert_eq!(payload["epoch"], 2);
    assert_eq!(payload["sessions"], 2);
}

#[test]
fn a_refresh_rebuilds_the_prompt_once_keeps_history_and_pins_tools() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    let output = chat(home.path(), &base, &["--toolset", "memory"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = server.join().unwrap().remove(0);
    let id = only_session(home.path());
    let first_system = system(&first);
    let first_tools = first["tools"].clone();
    assert!(first_system.starts_with("PERSONA_ONE") && first_system.contains("Fact A"));
    assert!(first_system.contains("Model: test"));
    assert!(first_system.contains("Platform: cli"));
    let pin = stored_pin(home.path(), &id).expect("tools pin persisted");
    assert_eq!(pin["version"], hermes_tools::TOOL_PIN_VERSION);
    assert_eq!(pin["tools"], first_tools);

    std::fs::write(home.path().join("SOUL.md"), "PERSONA_TWO").unwrap();
    std::fs::write(home.path().join("memories/MEMORY.md"), "Fact B").unwrap();
    // The tool schema changes on disk; the refresh keeps the session's pinned bytes.
    std::fs::write(
        home.path().join("config.yaml"),
        "memory:\n  user_profile_enabled: true\n",
    )
    .unwrap();
    let output = cli(home.path(), &["sessions", "refresh-prompts"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 session(s) with a stored prompt"),
        "{stdout}"
    );

    let (base, server) = serve(vec![answer()]);
    let output = chat(
        home.path(),
        &base,
        &["--resume", &id, "--toolset", "memory"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let refreshed = server.join().unwrap().remove(0);
    let refreshed_system = system(&refreshed);
    assert!(
        refreshed_system.starts_with("PERSONA_TWO"),
        "{refreshed_system}"
    );
    assert!(refreshed_system.contains("Fact B") && !refreshed_system.contains("Fact A"));
    assert_eq!(
        refreshed["tools"], first_tools,
        "refresh kept the pinned tools[]"
    );
    assert_eq!(
        refreshed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .count(),
        2,
        "history stayed intact"
    );
    assert_eq!(
        stored_prompt(home.path(), &id).as_deref(),
        Some(refreshed_system.as_str())
    );
    let epoch: i64 = db(home.path())
        .query_row(
            "SELECT CAST(json_extract(model_config, '$.prompt_refresh_epoch') AS INTEGER) \
             FROM session_metadata WHERE session_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, 1);

    // The request was consumed once: editing sources again without a request does not rebuild.
    std::fs::write(home.path().join("SOUL.md"), "PERSONA_THREE").unwrap();
    let (base, server) = serve(vec![answer()]);
    let output = chat(
        home.path(),
        &base,
        &["--resume", &id, "--toolset", "memory"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(system(&server.join().unwrap()[0]), refreshed_system);
}

#[test]
fn a_session_started_after_a_refresh_request_is_not_rebuilt_again() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let output = cli(home.path(), &["sessions", "refresh-prompts"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (base, server) = serve(vec![answer()]);
    let output = chat(home.path(), &base, &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = system(&server.join().unwrap()[0]);
    let id = only_session(home.path());
    let epoch: i64 = db(home.path())
        .query_row(
            "SELECT CAST(json_extract(model_config, '$.prompt_refresh_epoch') AS INTEGER) \
             FROM session_metadata WHERE session_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(epoch, 1);
    std::fs::write(home.path().join("SOUL.md"), "PERSONA_TWO").unwrap();
    let (base, server) = serve(vec![answer()]);
    let output = chat(home.path(), &base, &["--resume", &id]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(system(&server.join().unwrap()[0]), first);
}

#[test]
fn session_flag_refreshes_only_that_session() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    assert!(chat(home.path(), &base, &[]).status.success());
    server.join().unwrap();
    let session_a = db(home.path())
        .query_row(
            "SELECT session_id FROM session_metadata LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let (base, server) = serve(vec![answer()]);
    assert!(chat(home.path(), &base, &[]).status.success());
    server.join().unwrap();
    let session_b = db(home.path())
        .query_row(
            "SELECT session_id FROM session_metadata WHERE session_id != ?1 LIMIT 1",
            [&session_a],
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let original_b = stored_prompt(home.path(), &session_b).unwrap();
    std::fs::write(home.path().join("SOUL.md"), "PERSONA_TWO").unwrap();
    let output = cli(
        home.path(),
        &[
            "sessions",
            "refresh-prompts",
            "--session",
            &session_a,
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["session_id"], session_a.as_str());
    assert_eq!(payload["sessions"], 1);
    let (base, server) = serve(vec![answer(), answer()]);
    assert!(
        chat(home.path(), &base, &["--resume", &session_a])
            .status
            .success()
    );
    assert!(
        chat(home.path(), &base, &["--resume", &session_b])
            .status
            .success()
    );
    let requests = server.join().unwrap();
    assert!(system(&requests[0]).starts_with("PERSONA_TWO"));
    assert_eq!(system(&requests[1]), original_b);
}

#[test]
fn unknown_session_fails() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let output = cli(
        home.path(),
        &["sessions", "refresh-prompts", "--session", "nope", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("No session matches 'nope'."),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn runtime_identity_drift_rebuilds_the_stored_prompt() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    assert!(
        chat_model(home.path(), &base, "first-model", &[])
            .status
            .success()
    );
    let first = system(&server.join().unwrap()[0]);
    let id = only_session(home.path());
    assert!(first.contains("Model: first-model"));
    assert!(first.contains("Platform: cli"));

    let (base, server) = serve(vec![answer()]);
    assert!(
        chat_model(home.path(), &base, "second-model", &["--resume", &id])
            .status
            .success()
    );
    let rebuilt = system(&server.join().unwrap()[0]);
    assert!(rebuilt.contains("Model: second-model"));
    assert!(!rebuilt.contains("Model: first-model"));
    assert_eq!(
        stored_prompt(home.path(), &id).as_deref(),
        Some(rebuilt.as_str())
    );

    // Provider drift from an older stored prompt rebuilds too, even to no provider line.
    let stale = format!("{rebuilt}\n\nModel: second-model\nProvider: old-provider\nPlatform: cli");
    db(home.path())
        .execute(
            "UPDATE session_metadata SET system_prompt = ?1 WHERE session_id = ?2",
            rusqlite::params![stale, id],
        )
        .unwrap();
    let (base, server) = serve(vec![answer()]);
    assert!(
        chat_model(home.path(), &base, "second-model", &["--resume", &id])
            .status
            .success()
    );
    let rebuilt_again = system(&server.join().unwrap()[0]);
    assert!(!rebuilt_again.contains("Provider: old-provider"));
    assert!(rebuilt_again.contains("Model: second-model"));
}

#[test]
fn provider_drift_rebuilds_a_prompt_with_its_provider_trailer() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    let config = format!(
        "model:\n  default: test\n  provider: first\ncustom_providers:\n  - name: first\n    base_url: {base}\n    api_key: provider-key\n"
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = system(&server.join().unwrap()[0]);
    assert!(first.contains("Model: test"));
    assert!(first.contains("Provider: first"));
    let id = only_session(home.path());

    let (base, server) = serve(vec![answer()]);
    let config = format!(
        "model:\n  default: test\n  provider: second\ncustom_providers:\n  - name: second\n    base_url: {base}\n    api_key: provider-key\n"
    );
    std::fs::write(home.path().join("config.yaml"), config).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(home.path())
        .args(["chat", "-q", "Hi", "--resume", &id])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rebuilt = system(&server.join().unwrap()[0]);
    assert!(rebuilt.contains("Provider: second"));
    assert!(!rebuilt.contains("Provider: first"));
}

#[test]
fn a_resumed_session_restores_pinned_tool_bytes_and_new_sessions_get_current_schemas() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer()]);
    let output = chat(home.path(), &base, &["--toolset", "memory"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = server.join().unwrap().remove(0);
    let id = only_session(home.path());
    let pinned_tools = first["tools"].clone();
    assert!(
        pinned_tools.to_string().contains("\"enum\":[\"memory\"]"),
        "{pinned_tools}"
    );

    std::fs::write(
        home.path().join("config.yaml"),
        "memory:\n  user_profile_enabled: true\n",
    )
    .unwrap();
    let (base, server) = serve(vec![answer()]);
    let output = chat(
        home.path(),
        &base,
        &["--resume", &id, "--toolset", "memory"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let resumed = server.join().unwrap().remove(0);
    assert_eq!(resumed["tools"], pinned_tools);

    let (base, server) = serve(vec![answer()]);
    let output = chat(home.path(), &base, &["--toolset", "memory"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fresh = server.join().unwrap().remove(0);
    assert_ne!(fresh["tools"], pinned_tools);
    assert!(
        fresh["tools"]
            .to_string()
            .contains("\"enum\":[\"memory\",\"user\"]")
    );
}

#[tokio::test]
async fn warm_refresh_epoch_rebuilds_once_and_keeps_pinned_tools() {
    use hermes_contracts::SessionId;
    use hermes_gateway::session_prompt;
    use hermes_tools::{PromptIdentity, Tools, Toolset};

    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let id: SessionId = "warm-1".parse().unwrap();
    let mut tools = Tools::new(false, &[Toolset::MEMORY], None, home.path());
    let identity = PromptIdentity::new(
        Some("warm-model".to_owned()),
        Some("warm-provider".to_owned()),
        "cli",
    );
    let first = session_prompt::resolve_with_identity(
        home.path(),
        &id,
        &mut tools,
        Some("PERSONA_ONE".to_owned()),
        &identity,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(first.contains("PERSONA_ONE"));
    assert!(first.contains("Model: warm-model"));
    assert!(first.contains("Provider: warm-provider"));
    let pinned = tools.definitions().unwrap();
    let stored_pin = hermes_sqlite::stored_session_tool_pin(home.path().to_path_buf(), id.clone())
        .await
        .unwrap()
        .expect("pin persisted");
    assert_eq!(stored_pin["tools"], json!(pinned));

    std::fs::write(home.path().join("SOUL.md"), "PERSONA_TWO").unwrap();
    hermes_sqlite::request_prompt_refresh(home.path(), Some(id.as_str())).unwrap();
    let rebased = session_prompt::apply_refresh_epoch(
        home.path(),
        &id,
        &tools,
        Some("PERSONA_TWO".to_owned()),
    )
    .await
    .unwrap()
    .expect("epoch adopted");
    assert!(rebased.starts_with("PERSONA_TWO"));
    assert_eq!(tools.definitions().unwrap(), pinned);
    assert_eq!(
        hermes_sqlite::applied_prompt_epoch(home.path(), id.as_str()).unwrap(),
        1
    );
    assert_eq!(
        session_prompt::apply_refresh_epoch(
            home.path(),
            &id,
            &tools,
            Some("PERSONA_TWO".to_owned())
        )
        .await
        .unwrap(),
        None
    );
}

#[test]
fn sessions_refresh_expands_unique_prefix_and_resolves_compression_tip() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let (base, server) = serve(vec![answer(), answer()]);
    assert!(chat(home.path(), &base, &[]).status.success());
    assert!(chat(home.path(), &base, &[]).status.success());
    server.join().unwrap();
    let mut ids: Vec<String> = db(home.path())
        .prepare("SELECT session_id FROM session_metadata ORDER BY session_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    ids.sort();
    assert_eq!(ids.len(), 2);
    let root = ids[0].clone();
    let tip = ids[1].clone();
    {
        let connection = db(home.path());
        connection
            .execute(
                "UPDATE session_metadata SET end_reason = 'compression' WHERE session_id = ?1",
                [&root],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE session_metadata SET parent_session_id = ?2 WHERE session_id = ?1",
                [&tip, &root],
            )
            .unwrap();
    }
    let output = cli(
        home.path(),
        &["sessions", "refresh-prompts", "--session", &root, "--json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(payload["session_id"], tip.as_str());
    assert_eq!(
        hermes_sqlite::prompt_refresh_epoch(home.path(), &tip).unwrap(),
        1
    );
    assert_eq!(
        hermes_sqlite::prompt_refresh_epoch(home.path(), &root).unwrap(),
        0
    );
}

/// PR #194 diagnostics tests for the refresh-prompt epoch verb; preserved verbatim.
#[cfg(test)]
mod diagnostics_refresh_prompts_tests {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use hermes_contracts::{Message, SessionId};
    use hermes_runtime::Session;
    use hermes_sqlite::SqliteSession;
    use serde_json::Value;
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

    fn seed(state: &Path) -> PathBuf {
        let profile = state.join("profiles").join("coder");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
        profile
    }

    async fn session_with_prompt(profile: &Path, id: &str, prompt: &str) -> SessionId {
        let id: SessionId = id.parse().unwrap();
        let mut session = SqliteSession::open(profile.to_path_buf(), id.clone(), false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "hello".to_owned(),
            }])
            .await
            .unwrap();
        hermes_sqlite::pin_system_prompt(profile.to_path_buf(), id.clone(), prompt.to_owned())
            .await
            .unwrap();
        drop(session);
        id
    }

    #[tokio::test]
    async fn refresh_records_an_epoch_and_keeps_stored_prompts() {
        let temporary = TempDir::new().unwrap();
        let state = temporary.path().join("home");
        let profile = seed(&state);
        let first = session_with_prompt(&profile, "prompt-1", "old prompt one").await;
        let second = session_with_prompt(&profile, "prompt-2", "old prompt two").await;

        let output = cli(&state, &["sessions", "refresh-prompts", "--json"]);
        assert!(output.status.success(), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(
            text.contains("\"epoch\": 1, \"session_id\": null, \"sessions\": 2"),
            "{text}"
        );
        for id in [&first, &second] {
            assert!(
                hermes_sqlite::stored_system_prompt(profile.clone(), id.clone())
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        let again = cli(&state, &["sessions", "refresh-prompts", "--json"]);
        let payload: Value = serde_json::from_str(stdout(&again).trim()).unwrap();
        assert_eq!(payload["epoch"], 2);
        assert_eq!(payload["sessions"], 2);
    }

    #[tokio::test]
    async fn one_session_refresh_resolves_through_the_compression_tip() {
        let temporary = TempDir::new().unwrap();
        let state = temporary.path().join("home");
        let profile = seed(&state);
        let root = session_with_prompt(&profile, "prompt-1", "root prompt").await;
        let tip = session_with_prompt(&profile, "prompt-2", "tip prompt").await;
        {
            let connection = rusqlite::Connection::open(profile.join("sessions.sqlite3")).unwrap();
            connection
                .execute(
                    "UPDATE session_metadata SET end_reason = 'compression' WHERE session_id = ?1",
                    [root.as_str()],
                )
                .unwrap();
            connection
                .execute(
                    "UPDATE session_metadata SET parent_session_id = ?2 WHERE session_id = ?1",
                    [tip.as_str(), root.as_str()],
                )
                .unwrap();
        }

        let output = cli(
            &state,
            &[
                "sessions",
                "refresh-prompts",
                "--session",
                root.as_str(),
                "--json",
            ],
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let payload: Value = serde_json::from_str(stdout(&output).trim()).unwrap();
        assert_eq!(payload["session_id"], tip.as_str());
        assert_eq!(payload["sessions"], 1);
        assert_eq!(
            hermes_sqlite::prompt_refresh_epoch(&profile, tip.as_str()).unwrap(),
            1
        );
        assert_eq!(
            hermes_sqlite::prompt_refresh_epoch(&profile, root.as_str()).unwrap(),
            0
        );

        let text = stdout(&cli(
            &state,
            &["sessions", "refresh-prompts", "--session", tip.as_str()],
        ));
        assert!(
            text.contains(&format!(
                "Requested a system prompt refresh for {} (1 session(s) with a stored prompt).",
                tip.as_str()
            )),
            "{text}"
        );
        assert!(
            text.contains("Each rebuilds its prompt from the current SOUL.md"),
            "{text}"
        );

        let missing = cli(
            &state,
            &["sessions", "refresh-prompts", "--session", "nope", "--json"],
        );
        assert_eq!(missing.status.code(), Some(1));
        assert!(
            stdout(&missing).contains("No session matches 'nope'."),
            "{}",
            stdout(&missing)
        );
    }

    #[tokio::test]
    async fn a_session_rebuilds_its_prompt_once_after_a_request_and_across_restarts() {
        let temporary = TempDir::new().unwrap();
        let state = temporary.path().join("home");
        let profile = seed(&state);
        let id = session_with_prompt(&profile, "prompt-1", "old prompt").await;
        let resolve = || async {
            let mut tools = hermes_tools::Tools::new(false, &[], None, &profile);
            hermes_gateway::session_prompt::resolve(
                &profile,
                &id,
                &mut tools,
                Some("fresh soul persona".to_owned()),
            )
            .await
            .unwrap()
        };

        // No request: the stored prompt is replayed verbatim.
        assert_eq!(resolve().await.as_deref(), Some("old prompt"));

        let output = cli(&state, &["sessions", "refresh-prompts"]);
        assert!(output.status.success(), "{}", stderr(&output));
        let rebuilt = resolve().await.unwrap();
        assert_ne!(rebuilt, "old prompt");
        assert!(rebuilt.contains("fresh soul persona"), "{rebuilt}");
        assert_eq!(
            hermes_sqlite::applied_prompt_epoch(&profile, id.as_str()).unwrap(),
            1
        );
        // The request is satisfied: later turns (and restarts) reuse the rebuilt bytes.
        assert_eq!(resolve().await.as_deref(), Some(rebuilt.as_str()));
    }
}
