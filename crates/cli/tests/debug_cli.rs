use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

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
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("logs/agent.log"),
        format!("2026-12-08 INFO agent token sk-{} here\n", "De2f".repeat(6)),
    )
    .unwrap();
    std::fs::write(profile.join("logs/errors.log"), "2026-12-08 ERROR boom\n").unwrap();
    profile
}

#[test]
fn local_share_prints_the_dump_and_redacted_log_tails() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);

    let output = cli(&state, &["debug", "share", "--local", "--lines", "5"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("--- hermes dump ---"), "{text}");
    assert!(text.contains("--- agent.log (last 5 lines) ---"), "{text}");
    assert!(text.contains("--- errors.log (last 5 lines) ---"), "{text}");
    assert!(text.contains("ERROR boom"), "{text}");
    assert!(text.contains("«redacted:sk-…»"), "{text}");
    assert!(!text.contains("sk-De2f"), "{text}");

    let unredacted = stdout(&cli(
        &state,
        &["debug", "share", "--local", "--no-redact", "--lines", "5"],
    ));
    assert!(unredacted.contains("sk-De2f"), "{unredacted}");
}

type Recorded = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

/// A loopback stand-in for paste.rs/dpaste/Nous; `paste_status` is what POST /paste returns.
fn serve(paste_status: u16) -> (String, Recorded) {
    let recorded: Recorded = Arc::default();
    let (sender, receiver) = std::sync::mpsc::channel();
    let log = recorded.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            sender.send(base.clone()).unwrap();
            let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
                let log = log.clone();
                let base = base.clone();
                async move {
                    let method = request.method().to_string();
                    let path = request.uri().path().to_owned();
                    let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                        .await
                        .unwrap()
                        .to_vec();
                    log.lock().unwrap().push((method.clone(), path.clone(), body));
                    let reply = match (method.as_str(), path.as_str()) {
                        ("POST", "/paste/") if paste_status == 200 => {
                            (200, format!("{base}/paste/abc123"))
                        }
                        ("POST", "/paste/") => (paste_status, "nope".to_owned()),
                        ("POST", "/dpaste/api/") => (200, format!("{base}/dpaste/xyz")),
                        ("DELETE", "/paste/abc123") => (200, String::new()),
                        ("POST", "/api/diagnostics/upload-url") => (
                            200,
                            format!(
                                "{{\"uploadUrl\":\"{base}/s3/put\",\"viewUrl\":\"{base}/view/1\",\"id\":\"1\",\"expiresAt\":\"later\"}}"
                            ),
                        ),
                        ("PUT", "/s3/put") => (200, String::new()),
                        _ => (404, String::new()),
                    };
                    (
                        axum::http::StatusCode::from_u16(reply.0).unwrap(),
                        reply.1,
                    )
                }
            });
            axum::serve(listener, app).await.unwrap();
        });
    });
    (receiver.recv().unwrap(), recorded)
}

fn cli_env(state: &Path, arguments: &[&str], base: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HERMES_DEBUG_PASTE_RS_URL", format!("{base}/paste/"))
        .env("HERMES_DEBUG_DPASTE_URL", format!("{base}/dpaste/api/"))
        .env("HERMES_DIAGNOSTICS_BASE_URL", base)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn share_uploads_only_the_allowlisted_summary_and_schedules_deletion() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, recorded) = serve(200);

    let output = cli_env(&state, &["debug", "share", "--yes"], &base);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("PUBLIC paste service"), "{text}");
    assert!(
        text.contains(&format!("Report  {base}/paste/abc123")),
        "{text}"
    );
    assert!(
        text.contains("Pastes will auto-delete in 6 hours."),
        "{text}"
    );
    let requests = recorded.lock().unwrap();
    let body = String::from_utf8_lossy(&requests[0].2).into_owned();
    assert!(body.contains("--- hermes debug summary ---"), "{body}");
    assert!(body.contains("errors.log"), "{body}");
    assert!(!body.contains("boom"), "{body}");
    assert!(!body.contains("sk-De2f"), "{body}");
    let pending = std::fs::read_to_string(profile.join("pastes/pending.json")).unwrap();
    assert!(pending.contains("abc123"), "{pending}");
}

#[test]
fn share_falls_back_to_dpaste_and_warns_it_cannot_be_deleted() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, recorded) = serve(500);

    let output = cli_env(&state, &["debug", "share", "--yes", "--expire", "3"], &base);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("fell back to dpaste.com"), "{text}");
    assert!(text.contains("stay public for 3 day(s)"), "{text}");
    let requests = recorded.lock().unwrap();
    let dpaste = String::from_utf8_lossy(&requests[1].2).into_owned();
    assert!(dpaste.contains("name=\"expiry_days\"\r\n\r\n3"), "{dpaste}");
    assert!(!profile.join("pastes/pending.json").exists());
}

#[test]
fn share_without_yes_refuses_when_stdin_is_not_a_terminal() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let (base, recorded) = serve(200);

    let output = cli_env(&state, &["debug", "share"], &base);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("Non-interactive mode requires --yes"));
    assert!(recorded.lock().unwrap().is_empty());
}

#[test]
fn failed_uploads_exit_one_with_the_local_hint() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli_env(&state, &["debug", "share", "--yes"], "http://127.0.0.1:9");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("Upload failed:"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("hermes debug share --local"));
}

#[test]
fn delete_removes_paste_rs_pastes_and_explains_refusals() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let (base, recorded) = serve(200);

    let output = cli_env(
        &state,
        &[
            "debug",
            "delete",
            &format!("{base}/paste/abc123"),
            "https://dpaste.com/ABC",
            "https://example.com/x",
        ],
        &base,
    );
    let text = stdout(&output);
    assert!(
        text.contains(&format!("\u{2713} Deleted: {base}/paste/abc123")),
        "{text}"
    );
    assert!(
        text.contains("dpaste.com pastes cannot be deleted"),
        "{text}"
    );
    assert!(text.contains("only paste.rs URLs are supported"), "{text}");
    assert_eq!(recorded.lock().unwrap()[0].0, "DELETE");

    let usage = stdout(&cli_env(&state, &["debug", "delete"], &base));
    assert!(
        usage.contains("Usage: hermes debug delete <url>"),
        "{usage}"
    );
    assert!(stdout(&cli_env(&state, &["debug"], &base)).contains("Usage: hermes debug <command>"));
}

#[test]
fn expired_pending_pastes_are_swept_on_entry() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let (base, recorded) = serve(200);
    std::fs::create_dir_all(profile.join("pastes")).unwrap();
    std::fs::write(
        profile.join("pastes/pending.json"),
        format!(
            "[{{\"url\":\"{base}/paste/abc123\",\"expire_at\":1}},{{\"url\":\"{base}/paste/later\",\"expire_at\":99999999999}}]"
        ),
    )
    .unwrap();

    let output = cli_env(&state, &["debug"], &base);
    assert!(output.status.success());
    assert_eq!(recorded.lock().unwrap()[0].1, "/paste/abc123");
    let pending = std::fs::read_to_string(profile.join("pastes/pending.json")).unwrap();
    assert!(
        !pending.contains("abc123") && pending.contains("later"),
        "{pending}"
    );
}

#[test]
fn nous_share_mints_a_url_and_puts_a_gzip_envelope() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let (base, recorded) = serve(200);

    let output = cli_env(&state, &["debug", "share", "--nous", "--yes"], &base);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains(&format!("View URL  {base}/view/1")), "{text}");
    assert!(
        text.contains("Auto-deletes at later (14-day retention)."),
        "{text}"
    );
    let requests = recorded.lock().unwrap();
    let mint = String::from_utf8_lossy(&requests[0].2).into_owned();
    assert!(
        mint.contains("\"contentType\":\"application/gzip\""),
        "{mint}"
    );
    let put = &requests[1];
    assert_eq!((put.0.as_str(), put.1.as_str()), ("PUT", "/s3/put"));
    assert_eq!(&put.2[..2], &[0x1f, 0x8b]);
    let raw = String::from_utf8_lossy(&put.2).into_owned();
    assert!(
        raw.contains("hermes-debug-share/1") && !raw.contains("sk-De2f"),
        "{raw}"
    );
}

#[test]
fn nous_failure_exits_one() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let output = cli_env(
        &state,
        &["debug", "share", "--nous", "--yes"],
        "http://127.0.0.1:9",
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("Nous upload failed:"));
}

#[test]
fn missing_logs_leave_only_the_dump() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();

    let output = cli(&state, &["debug", "share", "--local"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("--- hermes dump ---"), "{text}");
    assert!(
        text.contains("--- agent.log (last 200 lines) ---\n(file not found)"),
        "{text}"
    );
}
