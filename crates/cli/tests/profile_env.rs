//! The selected profile's `.env` feeds provider credentials; other profiles' files never do.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

fn serve_once() -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end().to_owned();
            if line.is_empty() {
                break;
            }
            headers.push(line);
        }
        let length = headers
            .iter()
            .find_map(|header| {
                header
                    .to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .map(str::to_owned)
            })
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut request = vec![0; length];
        reader.read_exact(&mut request).unwrap();
        let body = r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        headers
    });
    (base, server)
}

fn chat(
    state: &Path,
    profile: &str,
    base: &str,
    process_key: Option<&str>,
) -> std::process::Output {
    chat_with(state, profile, base, process_key, None, &[])
}

fn chat_with(
    state: &Path,
    profile: &str,
    base: &str,
    process_key: Option<&str>,
    cwd: Option<&Path>,
    env: &[(&str, &str)],
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env_remove("HERMES_RESPONSES_API_KEY")
        .env_remove("HERMES_MANAGED_DIR")
        .env_remove("OP_SERVICE_ACCOUNT_TOKEN");
    for (name, value) in env {
        command.env(name, value);
    }
    if let Some(key) = process_key {
        command.env("HERMES_RESPONSES_API_KEY", key);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", profile])
        .args(["chat", "-q", "Hi", "--model", "test", "--base-url", base])
        .args(["--api-mode", "codex_responses"])
        .output()
        .unwrap()
}

fn make_profile(state: &Path, name: &str, env: &str) {
    let dir = state.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), "{}\n").unwrap();
    std::fs::write(dir.join(".env"), env).unwrap();
}

#[test]
fn profile_dotenv_key_beats_process_env_and_never_prints() {
    let home = tempfile::tempdir().unwrap();
    make_profile(
        home.path(),
        "alpha",
        "HERMES_RESPONSES_API_KEY=alpha-file-key\n",
    );
    make_profile(
        home.path(),
        "bravo",
        "HERMES_RESPONSES_API_KEY=bravo-file-key\n",
    );

    let (base, server) = serve_once();
    let output = chat(home.path(), "alpha", &base, Some("shell-key"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h == "authorization: Bearer alpha-file-key")
    );
    let all = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(!all.contains("alpha-file-key") && !all.contains("bravo-file-key"));
}

#[test]
fn another_profiles_dotenv_never_supplies_a_key() {
    let home = tempfile::tempdir().unwrap();
    make_profile(home.path(), "alpha", "# no credentials\nBROKEN LINE\n=x\n");
    make_profile(
        home.path(),
        "bravo",
        "HERMES_RESPONSES_API_KEY=bravo-file-key\n",
    );

    let (base, server) = serve_once();
    let output = chat(home.path(), "alpha", &base, None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .all(|h| !h.to_ascii_lowercase().starts_with("authorization:"))
    );
}

#[test]
fn profile_dotenv_interpolates_variables_and_defaults() {
    let home = tempfile::tempdir().unwrap();
    make_profile(
        home.path(),
        "alpha",
        "BASE=alpha\nHERMES_RESPONSES_API_KEY=${BASE}-${UNSET_FOR_TEST:-fallback}\n",
    );

    let (base, server) = serve_once();
    let output = chat(home.path(), "alpha", &base, None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h == "authorization: Bearer alpha-fallback"),
        "{headers:?}"
    );
}

#[test]
fn project_dotenv_overrides_without_profile_env_and_only_fills_gaps_with_one() {
    let state = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join(".env"),
        "HERMES_RESPONSES_API_KEY=project-key\n",
    )
    .unwrap();
    let profile = state.path().join("profiles/alpha");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();

    let (base, server) = serve_once();
    let output = chat_with(
        state.path(),
        "alpha",
        &base,
        Some("shell-key"),
        Some(project.path()),
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h == "authorization: Bearer project-key"),
        "{headers:?}"
    );

    std::fs::write(
        profile.join(".env"),
        "HERMES_RESPONSES_API_KEY=profile-key\n",
    )
    .unwrap();
    let (base, server) = serve_once();
    let output = chat_with(
        state.path(),
        "alpha",
        &base,
        Some("shell-key"),
        Some(project.path()),
        &[],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h == "authorization: Bearer profile-key"),
        "{headers:?}"
    );
}

#[test]
fn managed_dotenv_overrides_the_profile() {
    let state = tempfile::tempdir().unwrap();
    let managed = tempfile::tempdir().unwrap();
    std::fs::write(
        managed.path().join(".env"),
        "HERMES_RESPONSES_API_KEY=managed-key\n",
    )
    .unwrap();
    make_profile(
        state.path(),
        "alpha",
        "HERMES_RESPONSES_API_KEY=profile-key\n",
    );

    let managed_dir = managed.path().to_str().unwrap();
    let (base, server) = serve_once();
    let output = chat_with(
        state.path(),
        "alpha",
        &base,
        Some("shell-key"),
        None,
        &[("HERMES_MANAGED_DIR", managed_dir)],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let headers = server.join().unwrap();
    assert!(
        headers
            .iter()
            .any(|h| h == "authorization: Bearer managed-key"),
        "{headers:?}"
    );
}
