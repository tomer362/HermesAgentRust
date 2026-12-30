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

/// Serve one canned JSON response per entry and return the request bodies.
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

fn chat(home: &Path, base: &str, mode: &str, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "k")
        .env("HERMES_ANTHROPIC_MESSAGES_API_KEY", "k")
        .env("HERMES_CODEX_RESPONSES_API_KEY", "k")
        .env("OPENAI_API_KEY", "k")
        .env("ANTHROPIC_API_KEY", "k")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", "Hi", "--model", "test", "--base-url", base])
        .args(["--api-mode", mode, "--json"])
        .args(extra)
        .output()
        .unwrap()
}

fn seed(home: &Path) {
    std::fs::write(home.join("SOUL.md"), "PERSONA_TEXT\n").unwrap();
    std::fs::create_dir_all(home.join("memories")).unwrap();
    std::fs::write(home.join("memories/MEMORY.md"), "Fact A\n§\nFact B").unwrap();
    std::fs::write(home.join("memories/USER.md"), "Likes tea").unwrap();
}

fn system_text(mode: &str, request: &Value) -> String {
    match mode {
        "chat_completions" => request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned(),
        "anthropic_messages" => match &request["system"] {
            Value::String(text) => text.clone(),
            blocks => blocks
                .as_array()
                .unwrap()
                .iter()
                .map(|block| block["text"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join("\n\n"),
        },
        _ => request["instructions"].as_str().unwrap().to_owned(),
    }
}

#[test]
fn every_provider_adapter_sends_persona_guidance_then_memory_blocks() {
    for mode in ["chat_completions", "anthropic_messages", "codex_responses"] {
        let home = tempfile::tempdir().unwrap();
        seed(home.path());
        let (base, server) = serve(vec![json!({})]);
        let _ = chat(home.path(), &base, mode, &["--toolset", "memory"]);
        let request = server.join().unwrap().remove(0);
        let system = system_text(mode, &request);
        let position = |needle: &str| {
            system
                .find(needle)
                .unwrap_or_else(|| panic!("{mode}: missing {needle} in {system}"))
        };
        assert!(system.starts_with(&format!(
            "PERSONA_TEXT\n\n{}\n\nYou have persistent memory",
            hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
        )));
        assert!(position("PERSONA_TEXT") < position("You have persistent memory"));
        assert!(position("You have persistent memory") < position("MEMORY (your personal notes)"));
        assert!(
            position("MEMORY (your personal notes)") < position("USER PROFILE (who the user is)")
        );
        assert!(system.contains("Fact A\n§\nFact B"));
        assert!(system.contains("Likes tea"));
        assert!(
            request["tools"].to_string().contains("\"name\":\"memory\""),
            "{mode}: {}",
            request["tools"]
        );
    }
}

#[test]
fn memory_is_injected_without_the_tool_but_guidance_needs_the_tool() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    std::fs::write(
        home.path().join("config.yaml"),
        "platform_toolsets:\n  cli: []\n",
    )
    .unwrap();
    let (base, server) = serve(vec![json!({})]);
    let _ = chat(home.path(), &base, "chat_completions", &[]);
    let request = server.join().unwrap().remove(0);
    let system = system_text("chat_completions", &request);
    assert!(system.contains("MEMORY (your personal notes)"));
    assert!(!system.contains("You have persistent memory"));
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| !tools.to_string().contains("\"memory\""))
    );
}

#[test]
fn disabled_stores_are_not_offered_or_injected() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    std::fs::write(
        home.path().join("config.yaml"),
        "memory:\n  memory_enabled: false\n  user_profile_enabled: false\n",
    )
    .unwrap();
    let (base, server) = serve(vec![json!({})]);
    let _ = chat(
        home.path(),
        &base,
        "chat_completions",
        &["--toolset", "memory"],
    );
    let request = server.join().unwrap().remove(0);
    let system = system_text("chat_completions", &request);
    assert_eq!(
        system,
        format!(
            "PERSONA_TEXT\n\n{}\n\nModel: test\nPlatform: cli",
            hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
        )
    );
    assert!(
        request
            .get("tools")
            .is_none_or(|tools| !tools.to_string().contains("\"memory\""))
    );
}

#[test]
fn mid_session_writes_reach_disk_but_not_the_current_prompt() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path());
    let arguments = json!({
        "target": "memory",
        "operations": [{"action": "add", "content": "Fact C"}]
    })
    .to_string();
    let (base, server) = serve(vec![
        json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{
            "role":"assistant","content":null,"tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"memory","arguments":arguments}}]}}]}),
        json!({"choices":[{"index":0,"finish_reason":"stop","message":{
            "role":"assistant","content":"Saved."}}]}),
    ]);
    let output = chat(
        home.path(),
        &base,
        "chat_completions",
        &["--toolset", "memory"],
    );
    let requests = server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first = system_text("chat_completions", &requests[0]);
    let second = system_text("chat_completions", &requests[1]);
    assert_eq!(first, second);
    assert!(!second.contains("Fact C"));
    let tool_message = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let result: Value = serde_json::from_str(tool_message["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["success"], true);
    assert_eq!(result["message"], "Applied 1 operation(s).");
    assert_eq!(
        std::fs::read_to_string(home.path().join("memories/MEMORY.md")).unwrap(),
        "Fact A\n§\nFact B\n§\nFact C"
    );

    // The next session loads the updated files.
    let (base, server) = serve(vec![json!({})]);
    let _ = chat(
        home.path(),
        &base,
        "chat_completions",
        &["--toolset", "memory"],
    );
    let next = system_text("chat_completions", &server.join().unwrap()[0]);
    assert!(next.contains("Fact C"));
}
