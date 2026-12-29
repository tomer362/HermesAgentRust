use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;

use tempfile::TempDir;

fn user_home(state: &Path) -> std::path::PathBuf {
    let home = state
        .parent()
        .map(|parent| parent.join("user-home"))
        .unwrap_or_else(|| state.join("user-home"));
    let _ = std::fs::create_dir_all(&home);
    home
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    let home = user_home(state);
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap()
}

fn cli_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let home = user_home(state);
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// Loopback metadata + artifact server; returns its base URL.
fn serve(metadata: String, artifact: Vec<u8>) -> String {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            sender
                .send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            let metadata = std::sync::Arc::new(metadata);
            let artifact = std::sync::Arc::new(artifact);
            let app = axum::Router::new()
                .route(
                    "/metadata.json",
                    axum::routing::get({
                        let metadata = metadata.clone();
                        move || {
                            let metadata = metadata.clone();
                            async move {
                                (
                                    axum::http::StatusCode::OK,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    (*metadata).clone(),
                                )
                            }
                        }
                    }),
                )
                .route(
                    "/hermes.bin",
                    axum::routing::get({
                        let artifact = artifact.clone();
                        move || {
                            let artifact = artifact.clone();
                            async move {
                                (
                                    axum::http::StatusCode::OK,
                                    [(
                                        axum::http::header::CONTENT_TYPE,
                                        "application/octet-stream",
                                    )],
                                    (*artifact).clone(),
                                )
                            }
                        }
                    }),
                );
            axum::serve(listener, app).await.unwrap();
        });
    });
    receiver.recv().unwrap()
}

fn metadata_for(version: &str, url: &str, sha256: &str, size: usize) -> String {
    serde_json::json!({
        "version": version,
        "channel": "stable",
        "notes": "test release",
        "artifacts": [
            {
                "platform": "*",
                "target": "hermes",
                "url": url,
                "sha256": sha256,
                "size": size,
            }
        ]
    })
    .to_string()
}

#[test]
fn check_plan_apply_verify_and_repair_with_loopback_metadata() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let artifact_bytes = b"#!/bin/sh\necho hermes-v2\n".to_vec();
    let digest = sha256_hex(&artifact_bytes);
    let (sender, receiver) = mpsc::channel();
    let artifact_for_server = artifact_bytes.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            sender.send(base.clone()).unwrap();
            let metadata = metadata_for(
                "9.9.9",
                &format!("{base}/hermes.bin"),
                &digest,
                artifact_bytes_len(&artifact_for_server),
            );
            let artifact = std::sync::Arc::new(artifact_for_server);
            let metadata = std::sync::Arc::new(metadata);
            let app = axum::Router::new()
                .route(
                    "/metadata.json",
                    axum::routing::get({
                        let metadata = metadata.clone();
                        move || {
                            let metadata = metadata.clone();
                            async move { (axum::http::StatusCode::OK, (*metadata).clone()) }
                        }
                    }),
                )
                .route(
                    "/hermes.bin",
                    axum::routing::get({
                        let artifact = artifact.clone();
                        move || {
                            let artifact = artifact.clone();
                            async move { (axum::http::StatusCode::OK, (*artifact).clone()) }
                        }
                    }),
                );
            axum::serve(listener, app).await.unwrap();
        });
    });
    let base = receiver.recv().unwrap();
    let metadata_url = format!("{base}/metadata.json");
    let install = temporary.path().join("install");
    let target = install.join("hermes");

    let check = cli(
        &state,
        &["update", "--check", "--json", "--metadata", &metadata_url],
    );
    assert!(check.status.success(), "{}", stderr(&check));
    let parsed: serde_json::Value = serde_json::from_str(stdout(&check).trim()).unwrap();
    assert_eq!(parsed["current_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(parsed["latest_version"], "9.9.9");
    assert_eq!(parsed["update_available"], serde_json::json!(true));
    assert!(!install.exists());

    let plan = cli(
        &state,
        &[
            "update",
            "--plan",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(plan.status.success(), "{}", stderr(&plan));
    let text = stdout(&plan);
    assert!(text.contains("Update plan:"), "{text}");
    assert!(text.contains("Available version: 9.9.9"), "{text}");
    assert!(text.contains(&target.display().to_string()), "{text}");
    assert!(text.contains("No changes made."), "{text}");
    assert!(!install.exists());

    let dry = cli(
        &state,
        &[
            "update",
            "--dry-run",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(stdout(&dry).contains("Dry run: no changes made."));
    assert!(!install.exists());

    let applied = cli(
        &state,
        &[
            "update",
            "--yes",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(applied.status.success(), "{}", stderr(&applied));
    let text = stdout(&applied);
    assert!(text.contains("Updated"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);

    let verified = cli(
        &state,
        &[
            "update",
            "--verify",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(verified.status.success(), "{}", stderr(&verified));
    assert!(stdout(&verified).contains("Installed artifact verified:"));

    std::fs::write(&target, b"corrupted").unwrap();
    let invalid = cli(
        &state,
        &[
            "update",
            "--verify",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert_eq!(invalid.status.code(), Some(1));
    assert!(
        stdout(&invalid).contains("Verification failed:"),
        "{}",
        stdout(&invalid)
    );

    let repaired = cli(
        &state,
        &[
            "update",
            "--repair",
            "--yes",
            "--metadata",
            &metadata_url,
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(repaired.status.success(), "{}", stderr(&repaired));
    assert!(
        stdout(&repaired).contains("Repaired"),
        "{}",
        stdout(&repaired)
    );
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);
    let backups: Vec<_> = std::fs::read_dir(&install)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".pre-update-"))
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(std::fs::read(backups[0].path()).unwrap(), b"corrupted");
}

fn artifact_bytes_len(bytes: &[u8]) -> usize {
    bytes.len()
}

#[test]
fn checksum_size_mismatch_and_confirmation_cancel_leave_target_untouched() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let install = temporary.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    let target = install.join("hermes");
    std::fs::write(&target, b"old-binary").unwrap();
    let artifact_bytes = b"new-binary".to_vec();
    let digest = sha256_hex(&artifact_bytes);
    // Point the server's artifact route at the fixture and write metadata files for each scenario.
    let base = serve(String::new(), artifact_bytes.clone());
    let metadata = metadata_for(
        "9.9.9",
        &format!("{base}/hermes.bin"),
        &digest,
        artifact_bytes.len(),
    );
    let metadata_path = temporary.path().join("metadata.json");
    std::fs::write(&metadata_path, &metadata).unwrap();

    let cancelled = cli_stdin(
        &state,
        &[
            "update",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
        "no\n",
    );
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    assert!(
        stdout(&cancelled).contains("Update cancelled."),
        "{}",
        stdout(&cancelled)
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"old-binary");

    // Wrong checksum: rejected before any write or backup.
    let bad_meta = temporary.path().join("bad-checksum.json");
    std::fs::write(
        &bad_meta,
        metadata_for(
            "9.9.9",
            &format!("{base}/hermes.bin"),
            &"0".repeat(64),
            artifact_bytes.len(),
        ),
    )
    .unwrap();
    let bad = cli(
        &state,
        &[
            "update",
            "--yes",
            "--metadata",
            bad_meta.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(!bad.status.success());
    assert!(
        stderr(&bad).contains("checksum mismatch"),
        "{}",
        stderr(&bad)
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"old-binary");

    // Wrong size: rejected too.
    let bad_size = temporary.path().join("bad-size.json");
    std::fs::write(
        &bad_size,
        metadata_for(
            "9.9.9",
            &format!("{base}/hermes.bin"),
            &digest,
            artifact_bytes.len() + 1,
        ),
    )
    .unwrap();
    let bad = cli(
        &state,
        &[
            "update",
            "--yes",
            "--metadata",
            bad_size.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(!bad.status.success());
    assert!(stderr(&bad).contains("size mismatch"), "{}", stderr(&bad));
    assert_eq!(std::fs::read(&target).unwrap(), b"old-binary");

    // Confirmed replacement keeps a pre-update backup of the old artifact.
    let applied = cli(
        &state,
        &[
            "update",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(applied.status.success(), "{}", stderr(&applied));
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);
    let backup = std::fs::read_dir(&install)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().contains(".pre-update-"))
        .unwrap();
    assert_eq!(std::fs::read(backup).unwrap(), b"old-binary");
}

#[test]
fn offline_metadata_file_local_artifact_and_unsafe_target_rejected() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let install = temporary.path().join("install");
    let artifact_path = temporary.path().join("hermes-new");
    let artifact_bytes = b"local-artifact-bytes".to_vec();
    std::fs::write(&artifact_path, &artifact_bytes).unwrap();
    let digest = sha256_hex(&artifact_bytes);
    let metadata_path = temporary.path().join("metadata.json");
    std::fs::write(
        &metadata_path,
        serde_json::json!({
            "version": "9.9.9",
            "channel": "stable",
            "artifact": {
                "target": "hermes",
                "path": artifact_path.display().to_string(),
                "sha256": digest,
                "size": artifact_bytes.len(),
            }
        })
        .to_string(),
    )
    .unwrap();
    let applied = cli(
        &state,
        &[
            "update",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(applied.status.success(), "{}", stderr(&applied));
    assert_eq!(
        std::fs::read(install.join("hermes")).unwrap(),
        artifact_bytes
    );

    let unsafe_metadata = temporary.path().join("unsafe.json");
    std::fs::write(
        &unsafe_metadata,
        serde_json::json!({
            "version": "9.9.9",
            "channel": "stable",
            "artifact": {
                "target": "../escape",
                "path": artifact_path.display().to_string(),
                "sha256": digest,
                "size": artifact_bytes.len(),
            }
        })
        .to_string(),
    )
    .unwrap();
    let refused = cli(
        &state,
        &[
            "update",
            "--plan",
            "--metadata",
            unsafe_metadata.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ],
    );
    assert!(!refused.status.success());
    assert!(
        format!("{}{}", stdout(&refused), stderr(&refused)).contains("unsafe target"),
        "{}{}",
        stdout(&refused),
        stderr(&refused)
    );
    assert!(!temporary.path().join("escape").exists());

    // Channel mismatch is refused.
    let wrong_channel = cli(
        &state,
        &[
            "update",
            "--check",
            "--channel",
            "canary",
            "--metadata",
            metadata_path.to_str().unwrap(),
        ],
    );
    assert!(!wrong_channel.status.success());
    assert!(
        stderr(&wrong_channel).contains("metadata is for channel"),
        "{}",
        stderr(&wrong_channel)
    );
}

#[test]
fn update_and_repair_run_pre_update_snapshot_config_migration_and_service_restart_hooks() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model:\n  default: hook-model\n_config_version: 55\n",
    )
    .unwrap();
    std::fs::write(state.join("sessions.sqlite3"), b"db").unwrap();
    let home = user_home(&state);
    let launch_agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&launch_agents).unwrap();
    std::fs::write(
        launch_agents.join("ai.hermes.gateway.plist"),
        format!("<plist>{}</plist>", state.display()),
    )
    .unwrap();
    let runner_log = temporary.path().join("runner.log");

    let install = temporary.path().join("install");
    let target = install.join("hermes");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(&target, b"old-binary").unwrap();
    let artifact_path = temporary.path().join("hermes-new");
    let artifact_bytes = b"hooked-artifact".to_vec();
    std::fs::write(&artifact_path, &artifact_bytes).unwrap();
    let digest = sha256_hex(&artifact_bytes);
    let metadata_path = temporary.path().join("metadata.json");
    std::fs::write(
        &metadata_path,
        serde_json::json!({
            "version": "9.9.9",
            "channel": "stable",
            "artifact": {
                "target": "hermes",
                "path": artifact_path.display().to_string(),
                "sha256": digest,
                "size": artifact_bytes.len(),
            }
        })
        .to_string(),
    )
    .unwrap();
    let applied = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "update",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HERMES_FAKE_SERVICE_RUNNER", &runner_log)
        .output()
        .unwrap();
    assert!(applied.status.success(), "{}", stderr(&applied));
    let text = stdout(&applied);
    assert!(text.contains("Pre-update snapshot:"), "{text}");
    assert!(text.contains("Configuration migrated for"), "{text}");
    assert!(text.contains("Restarted macOS gateway service"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);
    let snapshots: Vec<_> = std::fs::read_dir(state.join("state-snapshots"))
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(snapshots.len(), 1);
    let snapshot_dir = &snapshots[0];
    assert!(
        snapshot_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with("-pre-update"))
    );
    assert!(
        std::fs::read_to_string(snapshot_dir.join("config.yaml"))
            .unwrap()
            .contains("_config_version: 55")
    );
    assert_eq!(
        std::fs::read(snapshot_dir.join("sessions.sqlite3")).unwrap(),
        b"db"
    );
    let live = hermes_config::document::parse_document(
        &std::fs::read_to_string(state.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(live["_config_version"], serde_json::json!(56));
    let calls = std::fs::read_to_string(&runner_log).unwrap();
    assert!(calls.contains("launchctl kickstart -k gui/"), "{calls}");

    std::fs::write(&target, b"corrupted").unwrap();
    let repaired = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "update",
            "--repair",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("HERMES_FAKE_SERVICE_RUNNER", &runner_log)
        .output()
        .unwrap();
    assert!(repaired.status.success(), "{}", stderr(&repaired));
    let text = stdout(&repaired);
    assert!(text.contains("Pre-update snapshot:"), "{text}");
    assert!(text.contains("Repaired"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), b"hooked-artifact");
    let remaining = std::fs::read_dir(state.join("state-snapshots"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .count();
    assert_eq!(remaining, 1);
}

fn make_state_db(path: &Path, rows: usize) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
         CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT);",
    )
    .unwrap();
    for index in 0..rows {
        conn.execute(
            "INSERT INTO sessions (name) VALUES (?1)",
            [format!("s{index}")],
        )
        .unwrap();
    }
    conn.execute("INSERT INTO messages (content) VALUES ('hello')", [])
        .unwrap();
}

#[test]
fn update_hooks_create_state_db_emergency_snapshots_and_guard_corruption() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "model:\n  default: hook-model\n_config_version: 55\n",
    )
    .unwrap();
    make_state_db(&state.join("state.db"), 5);
    std::fs::create_dir_all(state.join("profiles/work")).unwrap();
    std::fs::write(
        state.join("profiles/work/config.yaml"),
        "model:\n  default: work\n_config_version: 55\n",
    )
    .unwrap();
    make_state_db(&state.join("profiles/work/state.db"), 3);
    let home = user_home(&state);

    let install = temporary.path().join("install");
    let target = install.join("hermes");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::write(&target, b"old-binary").unwrap();
    let artifact_path = temporary.path().join("hermes-new");
    let artifact_bytes = b"state-db-hook-artifact".to_vec();
    std::fs::write(&artifact_path, &artifact_bytes).unwrap();
    let metadata_path = temporary.path().join("metadata.json");
    std::fs::write(
        &metadata_path,
        serde_json::json!({
            "version": "9.9.9",
            "channel": "stable",
            "artifact": {
                "target": "hermes",
                "path": artifact_path.display().to_string(),
                "sha256": sha256_hex(&artifact_bytes),
                "size": artifact_bytes.len(),
            }
        })
        .to_string(),
    )
    .unwrap();
    let applied = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "update",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap();
    assert!(applied.status.success(), "{}", stderr(&applied));
    let text = stdout(&applied);
    assert!(
        text.contains("Pre-update state.db backup (default home):"),
        "{text}"
    );
    assert!(
        text.contains("Pre-update state.db backup (profile work):"),
        "{text}"
    );
    let snapshots = |dir: &Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("state.db.pre-update-emergency-") && name.ends_with(".bak")
                    })
            })
            .collect()
    };
    let root_snapshots = snapshots(&state);
    let profile_snapshots = snapshots(&state.join("profiles/work"));
    assert_eq!(root_snapshots.len(), 1);
    assert_eq!(profile_snapshots.len(), 1);
    let conn = rusqlite::Connection::open(&root_snapshots[0]).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 5);
    let conn = rusqlite::Connection::open(state.join("state.db")).unwrap();
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 5);
    drop(conn);
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);

    // A corrupt DB at update time is reported by the post-update guard and never replaced by
    // an unrelated older snapshot.
    std::fs::write(&target, b"corrupted").unwrap();
    std::fs::write(state.join("state.db"), b"\x00".repeat(4096)).unwrap();
    let repaired = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "update",
            "--repair",
            "--yes",
            "--metadata",
            metadata_path.to_str().unwrap(),
            "--install-dir",
            install.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap();
    assert!(repaired.status.success(), "{}", stderr(&repaired));
    let text = stdout(&repaired);
    assert!(
        text.contains("state.db is corrupted after update (default home)"),
        "{text}"
    );
    assert!(
        text.contains("No state.db snapshot from this update"),
        "{text}"
    );
    assert_eq!(
        std::fs::read(state.join("state.db")).unwrap(),
        vec![0u8; 4096]
    );
    assert_eq!(std::fs::read(&target).unwrap(), artifact_bytes);
}
