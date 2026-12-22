use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rusqlite::Connection;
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

fn cli_with_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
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
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::write(profile.join("config.yaml"), "model: {}\n").unwrap();
    std::fs::write(profile.join(".env"), "KEY=value\n").unwrap();
    std::fs::write(profile.join("sessions.sqlite3"), b"db").unwrap();
    std::fs::write(profile.join("cron/jobs.json"), "{}").unwrap();
    profile
}

fn seed_rich(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("cron")).unwrap();
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::create_dir_all(profile.join("logs")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n_config_version: 1\n",
    )
    .unwrap();
    std::fs::write(profile.join(".env"), "OPENROUTER_API_KEY=secret\n").unwrap();
    std::fs::write(profile.join("cron/jobs.json"), "{\"jobs\":[]}").unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    std::fs::write(profile.join("logs/agent.log"), "log line\n").unwrap();
    let _ = std::fs::remove_file(profile.join("sessions.sqlite3"));
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE messages (
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT, sequence INTEGER NOT NULL
             );
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY, source TEXT, archived INTEGER NOT NULL DEFAULT 0,
                auto_archived INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO session_metadata(session_id, source) VALUES('one', 'cli');
             INSERT INTO messages(session_id, role, content, sequence) VALUES('one', 'user', 'hello', 1);",
        )
        .unwrap();
    profile
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0xedb8_8320
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc = table[((crc ^ *byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut central = Vec::new();
    for (name, contents) in files {
        let offset = data.len() as u32;
        data.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        data.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        data.extend_from_slice(&crc32(contents).to_le_bytes());
        data.extend_from_slice(&(contents.len() as u32).to_le_bytes());
        data.extend_from_slice(&(contents.len() as u32).to_le_bytes());
        data.extend_from_slice(&(name.len() as u16).to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(name.as_bytes());
        data.extend_from_slice(contents);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&crc32(contents).to_le_bytes());
        central.extend_from_slice(&(contents.len() as u32).to_le_bytes());
        central.extend_from_slice(&(contents.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = data.len() as u32;
    data.extend_from_slice(&central);
    data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    data.extend_from_slice(&[0, 0, 0, 0]);
    data.extend_from_slice(&(files.len() as u16).to_le_bytes());
    data.extend_from_slice(&(files.len() as u16).to_le_bytes());
    data.extend_from_slice(&(central.len() as u32).to_le_bytes());
    data.extend_from_slice(&central_offset.to_le_bytes());
    data.extend_from_slice(&0u16.to_le_bytes());
    data
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn manifest_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let files: Vec<serde_json::Value> = entries
        .iter()
        .map(|(path, data)| {
            serde_json::json!({
                "path": path,
                "size": data.len() as u64,
                "sha256": sha256_hex(data),
            })
        })
        .collect();
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "format": "hermes-rust-backup",
        "version": 1,
        "created_at": "2026-01-01T00:00:00Z",
        "files": files,
    }))
    .unwrap();
    let mut all: Vec<(&str, &[u8])> = vec![(".hermes-backup-manifest.json", &manifest)];
    all.extend_from_slice(entries);
    stored_zip(&all)
}

#[test]
fn quick_snapshot_copies_state_files() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let output = cli(&state, &["backup", "--quick"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("State snapshot created:"), "{text}");
    assert!(text.contains("snapshot(s) stored"), "{text}");

    let snapshots = profile.join("state-snapshots");
    let entries: Vec<PathBuf> = std::fs::read_dir(&snapshots)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    assert_eq!(entries.len(), 1);
    let snapshot = &entries[0];
    assert!(snapshot.join("config.yaml").is_file());
    assert!(snapshot.join(".env").is_file());
    assert!(snapshot.join("sessions.sqlite3").is_file());
    assert!(snapshot.join("cron/jobs.json").is_file());
    let manifest = std::fs::read_to_string(snapshot.join("manifest.json")).unwrap();
    assert!(manifest.contains("config.yaml"), "{manifest}");
}

#[test]
fn labels_collide_into_a_suffix() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    for _ in 0..2 {
        let output = cli(&state, &["backup", "--quick", "--label", "test"]);
        assert!(output.status.success());
    }
    let ids: Vec<String> = std::fs::read_dir(profile.join("state-snapshots"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.iter().all(|id| id.contains("-test")));
}

#[test]
fn sidecars_fail_quick_snapshot_and_full_backup_creates_a_zip() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    std::fs::write(profile.join("sessions.sqlite3-wal"), b"marker").unwrap();
    let sidecar = cli(&state, &["backup", "--quick"]);
    assert!(!sidecar.status.success());
    assert!(String::from_utf8_lossy(&sidecar.stderr).contains("sidecar"));

    std::fs::remove_dir_all(&profile).unwrap();
    let profile = seed_rich(&state);
    let archive = temporary.path().join("full.zip");
    let full = cli(&state, &["backup", "--output", archive.to_str().unwrap()]);
    assert!(full.status.success(), "{}", stderr(&full));
    let text = stdout(&full);
    assert!(text.contains("Backup complete:"), "{text}");
    assert!(archive.is_file());
    assert!(profile.join(".env").is_file());
}

#[test]
fn full_backup_and_restore_round_trip_skips_runtime_state_and_excluded_trees() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed_rich(&state);
    std::fs::create_dir_all(profile.join("hermes-agent")).unwrap();
    std::fs::write(profile.join("hermes-agent/run_agent.py"), "code").unwrap();
    std::fs::create_dir_all(profile.join("backups")).unwrap();
    std::fs::write(profile.join("backups/old.zip"), "old").unwrap();
    std::fs::create_dir_all(profile.join("state-snapshots/old")).unwrap();
    std::fs::write(profile.join("state-snapshots/old/manifest.json"), "{}").unwrap();
    std::fs::create_dir_all(profile.join("__pycache__")).unwrap();
    std::fs::write(profile.join("__pycache__/mod.pyc"), "pyc").unwrap();
    std::fs::write(profile.join("gateway.pid"), "123").unwrap();
    std::fs::write(profile.join("gateway_state.json"), "{\"platform\":\"x\"}").unwrap();

    let archive = temporary.path().join("roundtrip.zip");
    let backup = cli(&state, &["backup", "--output", archive.to_str().unwrap()]);
    assert!(backup.status.success(), "{}", stderr(&backup));

    // Mutate/delete live state so restore has something to prove.
    std::fs::write(profile.join("config.yaml"), "model:\n  default: changed\n").unwrap();
    std::fs::remove_file(profile.join(".env")).unwrap();
    std::fs::remove_file(profile.join("sessions.sqlite3")).unwrap();
    std::fs::remove_dir_all(profile.join("skills")).unwrap();
    std::fs::write(
        profile.join("gateway_state.json"),
        "{\"platform\":\"keep\"}",
    )
    .unwrap();
    // Remove the excluded trees too, so the assertion below proves the archive did not hold them.
    std::fs::remove_dir_all(profile.join("hermes-agent")).unwrap();
    std::fs::remove_dir_all(profile.join("backups")).unwrap();
    std::fs::remove_dir_all(profile.join("state-snapshots")).unwrap();
    std::fs::remove_dir_all(profile.join("__pycache__")).unwrap();
    std::fs::remove_file(profile.join("gateway.pid")).unwrap();

    let dry = cli(&state, &["import", archive.to_str().unwrap(), "--dry-run"]);
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(
        stdout(&dry).contains("Dry run: no files changed."),
        "{}",
        stdout(&dry)
    );
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("changed")
    );

    let cancelled = cli_with_stdin(&state, &["import", archive.to_str().unwrap()], "no\n");
    assert!(cancelled.status.success(), "{}", stderr(&cancelled));
    assert!(
        stdout(&cancelled).contains("Aborted."),
        "{}",
        stdout(&cancelled)
    );
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("changed")
    );

    let restored = cli(&state, &["restore", archive.to_str().unwrap(), "--force"]);
    assert!(restored.status.success(), "{}", stderr(&restored));
    let text = stdout(&restored);
    assert!(text.contains("Import complete:"), "{text}");
    assert!(
        text.contains("Done. Your Hermes configuration has been restored."),
        "{text}"
    );
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("safe-model")
    );
    assert_eq!(
        std::fs::read_to_string(profile.join(".env")).unwrap(),
        "OPENROUTER_API_KEY=secret\n"
    );
    assert!(profile.join("skills/demo/SKILL.md").is_file());
    assert_eq!(
        std::fs::read_to_string(profile.join("gateway_state.json")).unwrap(),
        "{\"platform\":\"keep\"}"
    );
    let connection = Connection::open(profile.join("sessions.sqlite3")).unwrap();
    let content: String = connection
        .query_row(
            "SELECT content FROM messages WHERE session_id = 'one'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(content, "hello");
    for excluded in [
        "hermes-agent/run_agent.py",
        "backups/old.zip",
        "state-snapshots/old/manifest.json",
        "__pycache__/mod.pyc",
        "gateway.pid",
    ] {
        assert!(
            !profile.join(excluded).exists(),
            "excluded path {excluded} was restored"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(profile.join(".env"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn restore_rejects_tampered_manifest_sqlite_traversal_and_corrupt_archives() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    // Manifest SHA-256 mismatch (member bytes changed with a valid CRC).
    let tampered = temporary.path().join("tampered.zip");
    std::fs::write(&tampered, {
        let manifest = serde_json::to_vec_pretty(&serde_json::json!({
            "format": "hermes-rust-backup",
            "version": 1,
            "created_at": "2026-01-01T00:00:00Z",
            "files": [{"path": "config.yaml", "size": 7, "sha256": sha256_hex(b"old!!!")}],
        }))
        .unwrap();
        stored_zip(&[
            (".hermes-backup-manifest.json", &manifest),
            ("config.yaml", b"new!!!\n"),
        ])
    })
    .unwrap();
    let failed = cli(&state, &["import", tampered.to_str().unwrap(), "--force"]);
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("integrity check"),
        "{}",
        stderr(&failed)
    );
    assert!(
        std::fs::read_to_string(profile.join("config.yaml"))
            .unwrap()
            .contains("model")
    );

    // Extra unlisted member.
    let extra_manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "format": "hermes-rust-backup",
        "version": 1,
        "created_at": "2026-01-01T00:00:00Z",
        "files": [{"path": "config.yaml", "size": 6, "sha256": sha256_hex(b"model\n")}],
    }))
    .unwrap();
    let extra = temporary.path().join("extra.zip");
    std::fs::write(
        &extra,
        stored_zip(&[
            (".hermes-backup-manifest.json", &extra_manifest),
            ("config.yaml", b"model\n"),
            ("injected.txt", b"bad"),
        ]),
    )
    .unwrap();
    let failed = cli(&state, &["import", extra.to_str().unwrap(), "--force"]);
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("does not match its manifest"),
        "{}",
        stderr(&failed)
    );

    // Invalid SQLite member.
    let bad_db = temporary.path().join("bad-db.zip");
    let db_bytes = b"not a sqlite database at all........................................";
    std::fs::write(&bad_db, manifest_zip(&[("sessions.sqlite3", db_bytes)])).unwrap();
    let failed = cli(&state, &["import", bad_db.to_str().unwrap(), "--force"]);
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("archived database"),
        "{}",
        stderr(&failed)
    );
    assert!(profile.join("config.yaml").is_file());

    // Path traversal in the manifest.
    let traversal = temporary.path().join("traversal.zip");
    let manifest = serde_json::to_vec_pretty(&serde_json::json!({
        "format": "hermes-rust-backup",
        "version": 1,
        "created_at": "2026-01-01T00:00:00Z",
        "files": [{"path": "../escape.txt", "size": 3, "sha256": sha256_hex(b"bad")}],
    }))
    .unwrap();
    std::fs::write(
        &traversal,
        stored_zip(&[
            (".hermes-backup-manifest.json", &manifest),
            ("../escape.txt", b"bad"),
        ]),
    )
    .unwrap();
    let failed = cli(&state, &["import", traversal.to_str().unwrap(), "--force"]);
    assert!(!failed.status.success());
    assert!(stderr(&failed).contains("unsafe"), "{}", stderr(&failed));
    assert!(!temporary.path().join("escape.txt").exists());

    // Corrupt/truncated zip.
    let corrupt = temporary.path().join("corrupt.zip");
    std::fs::write(&corrupt, b"PK\x03\x04truncated").unwrap();
    let failed = cli(&state, &["import", corrupt.to_str().unwrap(), "--force"]);
    assert!(!failed.status.success());
    assert!(
        stderr(&failed).contains("Not a valid zip file"),
        "{}",
        stderr(&failed)
    );
}

#[test]
fn restore_failure_rolls_back_previously_published_files() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let source = state.join("profiles/source");
    let target = state.join("profiles/coder");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::create_dir_all(target.join("conflict")).unwrap();
    std::fs::write(source.join("config.yaml"), "model:\n  default: new\n").unwrap();
    std::fs::write(source.join("a.txt"), "new-a\n").unwrap();
    // `conflict` is a file in the archive but a directory in the target, so publish fails
    // after config.yaml and a.txt have already been replaced.
    std::fs::write(source.join("conflict"), "file-in-archive\n").unwrap();
    std::fs::write(target.join("config.yaml"), "model:\n  default: old\n").unwrap();
    std::fs::write(target.join("a.txt"), "old-a\n").unwrap();
    std::fs::write(target.join("conflict/keep.txt"), "keep").unwrap();

    let archive = temporary.path().join("rollback.zip");
    let backup = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .arg("--profile")
        .arg("source")
        .args(["backup", "--output", archive.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(backup.status.success(), "{}", stderr(&backup));

    let restored = cli(&state, &["import", archive.to_str().unwrap(), "--force"]);
    assert!(!restored.status.success());
    let error = stderr(&restored);
    assert!(error.contains("rolled back"), "{error}");
    assert_eq!(
        std::fs::read_to_string(target.join("config.yaml")).unwrap(),
        "model:\n  default: old\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("a.txt")).unwrap(),
        "old-a\n"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("conflict/keep.txt")).unwrap(),
        "keep"
    );
}

#[test]
fn full_backup_prunes_only_default_named_zips() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed_rich(&state);
    let output = temporary.path().join("archives");
    std::fs::create_dir_all(&output).unwrap();
    for name in [
        "hermes-backup-2026-01-01-000000.zip",
        "hermes-backup-2026-01-02-000000.zip",
        "my-archive.zip",
    ] {
        std::fs::write(output.join(name), b"old").unwrap();
    }
    let backup = cli(
        &state,
        &[
            "backup",
            "--output",
            output.to_str().unwrap(),
            "--keep",
            "2",
        ],
    );
    assert!(backup.status.success(), "{}", stderr(&backup));
    assert!(
        stdout(&backup).contains("Pruned 1 older hermes-backup-*.zip"),
        "{}",
        stdout(&backup)
    );
    let mut names: Vec<String> = std::fs::read_dir(&output)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect();
    names.sort();
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(names.contains(&"my-archive.zip".to_owned()), "{names:?}");
    assert!(!names.contains(&"hermes-backup-2026-01-01-000000.zip".to_owned()));
    assert_eq!(
        names
            .iter()
            .filter(|name| name.starts_with("hermes-backup-"))
            .count(),
        2
    );
}
