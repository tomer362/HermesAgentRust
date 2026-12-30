#![forbid(unsafe_code)]
//! CLI loopback test for injectable remote Skills Hub search/install/check/URL flows.
//! All endpoint overrides point at a local fixture server; no real network is used.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{Value, json};
use tempfile::TempDir;

struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start<F>(build: F) -> Self
    where
        F: FnOnce(SocketAddr) -> Arc<dyn Fn(&str) -> (u16, Vec<u8>) + Send + Sync>,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = build(addr);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let handler = Arc::clone(&handler);
                let _ = std::thread::spawn(move || {
                    let _ = serve(&mut stream, handler.as_ref());
                });
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve(stream: &mut TcpStream, handler: &dyn Fn(&str) -> (u16, Vec<u8>)) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buffer);
    let target = text
        .split("\r\n")
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let (status, body) = handler(target);
    let response = format!(
        "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("skills")).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

fn cli(state: &Path, base: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder"])
        .args(arguments)
        .env("HERMES_SKILLS_HUB_REMOTE", "1")
        .env("HERMES_SKILLS_HUB_GITHUB_API_URL", format!("{base}/github"))
        .env("HERMES_SKILLS_HUB_GITHUB_RAW_URL", format!("{base}/raw"))
        .env("HERMES_SKILLS_HUB_CLAWHUB_URL", format!("{base}/clawhub"))
        .env(
            "HERMES_SKILLS_HUB_SKILLS_SH_URL",
            format!("{base}/skills-sh"),
        )
        .env(
            "HERMES_SKILLS_HUB_HERMES_INDEX_URL",
            format!("{base}/hermes-index/skills-index.json"),
        )
        .env("HERMES_SKILLS_HUB_LOBEHUB_URL", format!("{base}/lobehub"))
        .env(
            "HERMES_SKILLS_HUB_BROWSE_SH_URL",
            format!("{base}/browse-sh"),
        )
        .env("HERMES_ALLOW_PRIVATE_URLS", "true")
        .env_remove("HERMES_BUNDLED_SKILLS")
        .env_remove("HERMES_SKILLS_HUB_OPTIONAL_SKILLS")
        .env_remove("HERMES_OPTIONAL_SKILLS")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn json_response(value: Value) -> (u16, Vec<u8>) {
    (200, value.to_string().into_bytes())
}

#[test]
fn cli_remote_search_install_update_check_and_url_install_use_loopback_fixtures() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::create_dir_all(profile.join("skills/.hub")).unwrap();
    std::fs::write(
        profile.join("skills/.hub/taps.json"),
        json!({"taps": [{"repo": "acme/skills", "path": "skills/"}]}).to_string(),
    )
    .unwrap();
    let version = Arc::new(AtomicU32::new(1));
    let requests = Arc::new(Mutex::new(Vec::<String>::new()));
    let request_log = Arc::clone(&requests);
    let fixture_version = Arc::clone(&version);
    let server = TestServer::start(move |_addr| {
        let version = Arc::clone(&fixture_version);
        Arc::new(move |target: &str| {
            request_log.lock().unwrap().push(target.to_owned());
            let (path, _query) = target.split_once('?').unwrap_or((target, ""));
            let v = version.load(Ordering::SeqCst);
            let skill_md = if v <= 1 {
                "---\nname: demo\ndescription: Demo skill.\n---\n# Demo\nVersion one.\n"
            } else {
                "---\nname: demo\ndescription: Demo skill v2.\n---\n# Demo\nVersion two.\n"
            };
            let sha = if v <= 1 {
                "b".repeat(40)
            } else {
                "c".repeat(40)
            };
            match path {
                "/github/repos/acme/skills" => json_response(json!({"default_branch": "main"})),
                "/github/repos/acme/skills/git/trees/main" => json_response(json!({
                    "sha": sha,
                    "truncated": false,
                    "tree": [{"path": "skills/demo/SKILL.md", "type": "blob", "mode": "100644"}]
                })),
                "/github/repos/acme/skills/contents/skills" => {
                    json_response(json!([{"type": "dir", "name": "demo"}]))
                }
                _ if path.starts_with("/raw/acme/skills/")
                    && path.ends_with("/skills/demo/SKILL.md") =>
                {
                    (200, skill_md.as_bytes().to_vec())
                }
                _ if path
                    .starts_with("/github/repos/acme/skills/contents/skills/demo/SKILL.md") =>
                {
                    (200, skill_md.as_bytes().to_vec())
                }
                "/skill.md" => (
                    200,
                    b"---\nname: url-demo\ndescription: Direct URL skill.\n---\n# URL\nBody.\n"
                        .to_vec(),
                ),
                "/SKILL.md" => (200, b"---\ndescription: no name\n---\nBody.\n".to_vec()),
                "/hermes-index/skills-index.json" => json_response(json!({
                    "skills": [{
                        "name": "demo",
                        "description": "Indexed demo skill.",
                        "source": "github",
                        "identifier": "github/acme/skills/skills/demo",
                        "trust_level": "community",
                        "repo": "acme/skills",
                        "path": "skills/demo",
                        "tags": ["demo"],
                        "resolved_github_id": "acme/skills/skills/demo",
                        "extra": {"provider": "NVIDIA"}
                    }]
                })),
                "/skills-sh/acme/skills/skills/demo" => (
                    200,
                    b"<html><a href=\"/security/agent-trust-hub\">Pass</a></html>".to_vec(),
                ),
                _ => (404, Vec::new()),
            }
        })
    });
    let base = server.base();

    let searched = cli(&state, &base, &["skills", "search", "demo", "--json"]);
    assert!(
        searched.status.success(),
        "{}",
        String::from_utf8_lossy(&searched.stderr)
    );
    let rows: Vec<Value> = serde_json::from_slice(&searched.stdout).unwrap();
    let remote = rows
        .iter()
        .find(|row| {
            row["name"] == "demo"
                && (row["identifier"] == "acme/skills/skills/demo"
                    || row["identifier"] == "github/acme/skills/skills/demo")
        })
        .unwrap_or_else(|| panic!("missing remote row in {rows:?}"));
    assert_eq!(remote["source"], "github");

    let installed = cli(
        &state,
        &base,
        &["skills", "install", "acme/skills/skills/demo", "--yes"],
    );
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let text = stdout(&installed);
    assert!(text.contains("Installed: demo"), "{text}");
    assert!(profile.join("skills/demo/SKILL.md").is_file());
    let lock: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("skills/.hub/lock.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(lock["installed"]["demo"]["source"], "github");
    assert_eq!(
        lock["installed"]["demo"]["identifier"],
        "acme/skills/skills/demo"
    );
    assert_eq!(
        lock["installed"]["demo"]["metadata"]["source_revision"],
        "b".repeat(40)
    );

    let checked = cli(&state, &base, &["skills", "check", "demo"]);
    assert!(checked.status.success());
    assert!(
        stdout(&checked).contains("up_to_date"),
        "{}",
        stdout(&checked)
    );

    // Index-backed search, provider filter and remote inspect preview.
    let index_search = cli(
        &state,
        &base,
        &[
            "skills",
            "search",
            "demo",
            "--source",
            "hermes-index",
            "--json",
        ],
    );
    assert!(
        index_search.status.success(),
        "{}",
        String::from_utf8_lossy(&index_search.stderr)
    );
    let index_rows: Vec<Value> = serde_json::from_slice(&index_search.stdout).unwrap();
    assert!(
        index_rows
            .iter()
            .any(|row| row["identifier"] == "github/acme/skills/skills/demo"
                && row["extra"]["provider"] == "NVIDIA"),
        "{index_rows:?}"
    );
    let provider_search = cli(
        &state,
        &base,
        &["skills", "search", "demo", "--source", "nvidia", "--json"],
    );
    let provider_rows: Vec<Value> = serde_json::from_slice(&provider_search.stdout).unwrap();
    assert!(!provider_rows.is_empty());
    assert!(
        provider_rows
            .iter()
            .all(|row| row["extra"]["provider"] == "NVIDIA"),
        "{provider_rows:?}"
    );
    let inspected = cli(
        &state,
        &base,
        &["skills", "inspect", "acme/skills/skills/demo", "--json"],
    );
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let inspected_value: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(inspected_value["name"], "demo");
    assert_eq!(inspected_value["source"], "github");
    assert!(
        inspected_value["skill_md_preview"]
            .as_str()
            .unwrap()
            .contains("Version one"),
        "{inspected_value}"
    );

    version.store(2, Ordering::SeqCst);
    let update = cli(&state, &base, &["skills", "check", "demo"]);
    assert!(update.status.success());
    let update_text = stdout(&update);
    assert!(update_text.contains("update_available"), "{update_text}");
    assert!(
        update_text.contains("1 update(s) available"),
        "{update_text}"
    );
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .any(|target| target.contains("/raw/acme/skills/")
                || target.contains("/contents/skills/demo"))
    );

    // `skills update` skips locally edited skills unless --force, which overwrites edits but
    // does not bypass the scan gate.
    let installed_file = profile.join("skills/demo/SKILL.md");
    let original = std::fs::read_to_string(&installed_file).unwrap();
    std::fs::write(&installed_file, format!("{original}\nLocal edit.\n")).unwrap();
    let skipped = cli(&state, &base, &["skills", "update", "demo"]);
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    let skipped_text = stdout(&skipped);
    assert!(skipped_text.contains("Skipping: demo"), "{skipped_text}");
    assert!(
        std::fs::read_to_string(&installed_file)
            .unwrap()
            .contains("Local edit."),
    );
    let forced = cli(&state, &base, &["skills", "update", "demo", "--force"]);
    assert!(
        forced.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&forced.stderr),
        String::from_utf8_lossy(&forced.stdout)
    );
    let forced_text = stdout(&forced);
    assert!(forced_text.contains("Updated: demo"), "{forced_text}");
    let updated_file = std::fs::read_to_string(&installed_file).unwrap();
    assert!(updated_file.contains("Version two."), "{updated_file}");
    assert!(!updated_file.contains("Local edit."), "{updated_file}");
    let lock: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("skills/.hub/lock.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        lock["installed"]["demo"]["metadata"]["source_revision"],
        "c".repeat(40)
    );
    let checked_again = cli(&state, &base, &["skills", "check", "demo"]);
    assert!(stdout(&checked_again).contains("up_to_date"));

    let url = cli(
        &state,
        &base,
        &["skills", "install", &format!("{base}/skill.md"), "--yes"],
    );
    assert!(
        url.status.success(),
        "{}",
        String::from_utf8_lossy(&url.stderr)
    );
    assert!(stdout(&url).contains("Installed: url-demo"));
    assert!(profile.join("skills/url-demo/SKILL.md").is_file());

    let unnamed = cli(
        &state,
        &base,
        &["skills", "install", &format!("{base}/SKILL.md"), "--yes"],
    );
    assert_eq!(unnamed.status.code(), Some(1));
    let unnamed_text = stdout(&unnamed);
    assert!(
        unnamed_text.contains("Cannot install from URL"),
        "{unnamed_text}"
    );
    let named = cli(
        &state,
        &base,
        &[
            "skills",
            "install",
            &format!("{base}/SKILL.md"),
            "--yes",
            "--name",
            "named-url",
        ],
    );
    assert!(
        named.status.success(),
        "{}",
        String::from_utf8_lossy(&named.stderr)
    );
    assert!(stdout(&named).contains("Installed: named-url"));
    let lock: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("skills/.hub/lock.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(lock["installed"]["named-url"]["source"], "url");
}

#[test]
fn cli_remote_install_classifies_stale_index_entries_and_generic_failures() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let _ = profile;
    let server = TestServer::start(move |_addr| {
        Arc::new(move |target: &str| {
            let (path, _) = target.split_once('?').unwrap_or((target, ""));
            match path {
                "/hermes-index/skills-index.json" => json_response(json!({
                    "skills": [{
                        "name": "gone",
                        "description": "Gone upstream.",
                        "source": "github",
                        "identifier": "github/acme/stale/skills/gone",
                        "trust_level": "community",
                        "repo": "acme/stale",
                        "path": "skills/gone"
                    }]
                })),
                _ => (404, Vec::new()),
            }
        })
    });
    let base = server.base();
    let stale = cli(
        &state,
        &base,
        &["skills", "install", "acme/stale/skills/gone", "--yes"],
    );
    assert_eq!(stale.status.code(), Some(1), "{}", stdout(&stale));
    let text = stdout(&stale);
    assert!(text.contains("Stale index entry"), "{text}");
    assert!(text.contains("hermes-index"), "{text}");
    assert!(!text.contains("Could not download"), "{text}");

    let generic = cli(
        &state,
        &base,
        &["skills", "install", "acme/missing/skills/absent", "--yes"],
    );
    assert_eq!(generic.status.code(), Some(1), "{}", stdout(&generic));
    let text = stdout(&generic);
    assert!(
        text.contains("Could not download 'acme/missing/skills/absent'"),
        "{text}"
    );
    assert!(!text.contains("Stale index entry"), "{text}");
}
