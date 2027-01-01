use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use rusqlite::Connection;
use tempfile::TempDir;

fn user_home(state: &Path) -> PathBuf {
    let home = state
        .parent()
        .map(|parent| parent.join("user-home"))
        .unwrap_or_else(|| state.join("user-home"));
    let _ = std::fs::create_dir_all(&home);
    home
}

fn cli_plain_home(state: &Path, home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    let home = user_home(state);
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .output()
        .unwrap()
}

fn cli_with_home(state: &Path, home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

fn cli_with_stdin(state: &Path, arguments: &[&str], input: &str) -> Output {
    let home = user_home(state);
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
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

#[test]
fn manifestless_prefixed_zip_restores_and_recreates_profile_wrappers() {
    for (index, prefix) in [".hermes/", "hermes/"].iter().enumerate() {
        let temporary = TempDir::new().unwrap();
        let state = temporary.path().join(format!("state-{index}"));
        let home = temporary.path().join(format!("home-{index}"));
        std::fs::create_dir_all(&home).unwrap();
        let archive = temporary.path().join(format!("upstream-{index}.zip"));
        let config_name = format!("{prefix}config.yaml");
        let env_name = format!("{prefix}.env");
        let valid_name = format!("{prefix}profiles/valid/config.yaml");
        let empty_name = format!("{prefix}profiles/empty/readme.txt");
        let skill_name = format!("{prefix}skills/demo/SKILL.md");
        let raw = stored_zip(&[
            (config_name.as_str(), b"model:\n  default: upstream\n"),
            (env_name.as_str(), b"KEY=value\n"),
            (valid_name.as_str(), b"model:\n  default: valid\n"),
            (empty_name.as_str(), b"nothing here\n"),
            (skill_name.as_str(), b"# Demo\n"),
        ]);
        std::fs::write(&archive, raw).unwrap();

        let restored = cli_plain_home(
            &state,
            &home,
            &["import", archive.to_str().unwrap(), "--force"],
        );
        assert!(restored.status.success(), "{}", stderr(&restored));
        let text = stdout(&restored);
        assert!(text.contains("Detected archive prefix:"), "{text}");
        assert!(
            std::fs::read_to_string(state.join("config.yaml"))
                .unwrap()
                .contains("upstream")
        );
        assert_eq!(
            std::fs::read_to_string(state.join("skills/demo/SKILL.md")).unwrap(),
            "# Demo\n"
        );
        assert!(state.join("profiles/valid/config.yaml").is_file());
        let wrapper_name = |alias: &str| {
            if cfg!(windows) {
                format!("{alias}.bat")
            } else {
                alias.to_owned()
            }
        };
        assert!(
            home.join(".local/bin")
                .join(wrapper_name("valid"))
                .is_file(),
            "profile wrapper was not restored under {}",
            home.display()
        );
        assert!(!home.join(".local/bin").join(wrapper_name("empty")).exists());
        assert!(text.contains("Profile aliases restored: valid"), "{text}");
    }
}

#[test]
fn manifestless_zip_restores_external_memory_provider_state_under_home() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let archive = temporary.path().join("manifestless.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("config.yaml", b"model: {}\n"),
            (".env", b"KEY=value\n"),
            ("state.db", b""),
            ("_external/.honcho/config.json", b"{\"peer\":\"bob\"}"),
        ]),
    )
    .unwrap();
    let restored = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    let text = stdout(&restored);
    assert!(
        text.contains("Restored 1 memory-provider file(s)"),
        "{text}"
    );
    let external = home.join(".honcho/config.json");
    assert_eq!(
        std::fs::read_to_string(&external).unwrap(),
        "{\"peer\":\"bob\"}"
    );
    assert!(!state.join("_external").exists());
    assert!(!state.join(".honcho").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&external).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(unix)]
#[test]
fn full_backup_restore_sqlite_replaces_hot_wal_and_does_not_serve_old_rows() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let snapshot_path = temporary.path().join("snapshot-state.db");
    {
        let conn = Connection::open(&snapshot_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
             CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT);",
        )
        .unwrap();
        for index in 0..25 {
            conn.execute(
                "INSERT INTO sessions (name) VALUES (?1)",
                [format!("snap{index}")],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO messages (content) VALUES ('hello')", [])
            .unwrap();
    }
    let snapshot_bytes = std::fs::read(&snapshot_path).unwrap();

    let live = state.join("state.db");
    let conn = Connection::open(&live).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE sessions (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
         CREATE TABLE messages (id INTEGER PRIMARY KEY, content TEXT);
         INSERT INTO sessions (name) VALUES ('old0'), ('old1'), ('old2');",
    )
    .unwrap();
    let holding = temporary.path().join("holding");
    std::fs::create_dir_all(&holding).unwrap();
    for suffix in ["", "-wal", "-shm"] {
        let source = state.join(format!("state.db{suffix}"));
        if source.exists() {
            std::fs::copy(&source, holding.join(format!("state.db{suffix}"))).unwrap();
        }
    }
    drop(conn);
    for suffix in ["", "-wal", "-shm"] {
        let held = holding.join(format!("state.db{suffix}"));
        if held.exists() {
            std::fs::copy(&held, state.join(format!("state.db{suffix}"))).unwrap();
        }
    }
    assert!(state.join("state.db-wal").exists());

    let archive = temporary.path().join("restore-db.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("config.yaml", b"model:\n  default: restored\n"),
            ("state.db", snapshot_bytes.as_slice()),
        ]),
    )
    .unwrap();
    let restored = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    let conn = Connection::open(&live).unwrap();
    let sessions: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    let old: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE name LIKE 'old%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(sessions, 25);
    assert_eq!(old, 0);
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='messages'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 1);
}

#[test]
fn manifestless_dot_slash_and_backslash_prefix_restores_and_rejects_traversal() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let archive = temporary.path().join("prefixed.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("./hermes/", b""),
            (r"./hermes\config.yaml", b"model:\n  default: normalized\n"),
            ("hermes/.env", b"KEY=value\n"),
            ("hermes/skills/demo/SKILL.md", b"# Demo\n"),
        ]),
    )
    .unwrap();
    let restored = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    let text = stdout(&restored);
    assert!(
        text.contains("Detected archive prefix: \"hermes/\""),
        "{text}"
    );
    assert!(
        std::fs::read_to_string(state.join("config.yaml"))
            .unwrap()
            .contains("normalized")
    );
    assert_eq!(
        std::fs::read_to_string(state.join(".env")).unwrap(),
        "KEY=value\n"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("skills/demo/SKILL.md")).unwrap(),
        "# Demo\n"
    );

    let traversal = temporary.path().join("dot-traversal.zip");
    std::fs::write(
        &traversal,
        stored_zip(&[("config.yaml", b"model: {}\n"), ("./../escape.txt", b"bad")]),
    )
    .unwrap();
    let refused = cli_plain_home(
        &state,
        &home,
        &["import", traversal.to_str().unwrap(), "--force"],
    );
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("unsafe"), "{}", stderr(&refused));
    assert!(!temporary.path().join("escape.txt").exists());
}

#[test]
fn keep_host_import_preserves_root_host_config_env_and_nous_auth() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(state.join("profiles/writer")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host_config = "# Provisioned by Hermes Cloud\nmodel:\n  provider: nous  # host routing\n  default: Hermes-4\nnous:\n  guest: false\ncron:\n  preflight: true\ndashboard:\n  oauth:\n    client_id: agent:abc\ndisplay:\n  skin: mono  # my pick\n";
    std::fs::write(state.join("config.yaml"), host_config).unwrap();
    std::fs::write(
        state.join(".env"),
        "NOUS_API_KEY=DST-NOUS\nAPI_SERVER_KEY=DST-API\nOPENROUTER_API_KEY=DST-OR\n",
    )
    .unwrap();
    let host_auth = serde_json::json!({
        "version": 1,
        "active_provider": "nous",
        "providers": {
            "nous": {"access_token": "DST-NOUS", "refresh_token": "DST-NOUS-RT"},
            "openai-codex": {"tokens": {"access_token": "DST-CODEX"}}
        }
    });
    std::fs::write(state.join("auth.json"), host_auth.to_string()).unwrap();

    let source_auth = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "active_provider": "openrouter",
        "providers": {
            "nous": {"access_token": "SRC-NOUS"},
            "anthropic": {"access_token": "SRC-ANT"}
        }
    }))
    .unwrap();
    let source_profile_auth = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "providers": {
            "nous": {"access_token": "SRC-P-NOUS"},
            "anthropic": {"access_token": "SRC-P-ANT"}
        }
    }))
    .unwrap();
    let archive = temporary.path().join("source.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            (
                "config.yaml",
                b"# source agent\nmodel:\n  provider: openrouter\n  default: x/y\ndisplay:\n  skin: ares\nplatforms:\n  telegram:\n    enabled: true\n",
            ),
            (
                ".env",
                b"OPENROUTER_API_KEY=SRC-OR\nTELEGRAM_BOT_TOKEN=SRC-TG\nNOUS_API_KEY=SRC-NOUS\n",
            ),
            ("auth.json", source_auth.as_slice()),
            ("profiles/writer/auth.json", source_profile_auth.as_slice()),
            ("skills/demo/SKILL.md", b"# Demo\n"),
        ]),
    )
    .unwrap();

    // Dry-run validates the merge without writing anything.
    let dry = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
            "--dry-run",
        ],
    );
    assert!(dry.status.success(), "{}", stderr(&dry));
    assert!(stdout(&dry).contains("Keep-host mode"), "{}", stdout(&dry));
    assert_eq!(
        std::fs::read_to_string(state.join("config.yaml")).unwrap(),
        host_config
    );
    assert!(!state.join("skills").exists());

    let restored = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
        ],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert!(
        stdout(&restored).contains("Keep-host mode"),
        "{}",
        stdout(&restored)
    );

    let config_text = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    assert!(config_text.starts_with("# source agent\n"), "{config_text}");
    let config = hermes_config::document::parse_document(&config_text).unwrap();
    assert_eq!(config["model"]["provider"], serde_json::json!("nous"));
    assert_eq!(config["model"]["default"], serde_json::json!("Hermes-4"));
    assert_eq!(config["nous"]["guest"], serde_json::json!(false));
    assert_eq!(config["cron"]["preflight"], serde_json::json!(true));
    assert_eq!(
        config["dashboard"]["oauth"]["client_id"],
        serde_json::json!("agent:abc")
    );
    assert_eq!(config["display"]["skin"], serde_json::json!("ares"));
    assert_eq!(
        config["platforms"]["telegram"]["enabled"],
        serde_json::json!(true)
    );

    let env: std::collections::BTreeMap<String, String> =
        std::fs::read_to_string(state.join(".env"))
            .unwrap()
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once('=')?;
                Some((name.to_owned(), value.to_owned()))
            })
            .collect();
    assert_eq!(
        env.get("OPENROUTER_API_KEY").map(String::as_str),
        Some("SRC-OR")
    );
    assert_eq!(
        env.get("TELEGRAM_BOT_TOKEN").map(String::as_str),
        Some("SRC-TG")
    );
    assert_eq!(
        env.get("NOUS_API_KEY").map(String::as_str),
        Some("DST-NOUS")
    );
    assert_eq!(
        env.get("API_SERVER_KEY").map(String::as_str),
        Some("DST-API")
    );

    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["active_provider"], serde_json::json!("nous"));
    assert_eq!(
        auth["providers"]["nous"]["access_token"],
        serde_json::json!("DST-NOUS")
    );
    assert_eq!(
        auth["providers"]["anthropic"]["access_token"],
        serde_json::json!("SRC-ANT")
    );
    assert!(auth["providers"].get("openai-codex").is_none(), "{auth}");
    assert!(!auth.to_string().contains("SRC-NOUS"));
    let profile_auth: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(state.join("profiles/writer/auth.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        profile_auth["providers"]["anthropic"]["access_token"],
        serde_json::json!("SRC-P-ANT")
    );
    assert!(
        profile_auth["providers"].get("nous").is_none(),
        "{profile_auth}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("skills/demo/SKILL.md")).unwrap(),
        "# Demo\n"
    );
}

#[test]
fn full_backup_and_restore_include_external_memory_provider_paths() {
    let temporary = TempDir::new().unwrap();
    let source = temporary.path().join("source");
    let source_profile = source.join("profiles/coder");
    std::fs::create_dir_all(&source_profile).unwrap();
    let source_home = temporary.path().join("source-home");
    std::fs::create_dir_all(source_home.join(".honcho")).unwrap();
    std::fs::write(
        source_home.join(".honcho/config.json"),
        "{\"peer\":\"source\"}",
    )
    .unwrap();
    let outside = temporary.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("leak.json"), "{\"secret\":1}").unwrap();
    let outside_json = serde_json::to_string(&outside.display().to_string()).unwrap();
    std::fs::write(
        source_profile.join("config.yaml"),
        format!(
            "model:\n  default: external\nmemory:\n  provider: honcho\n  honcho:\n    backup_paths:\n      - \"~/.honcho\"\n      - {outside_json}\n"
        ),
    )
    .unwrap();
    std::fs::write(source_profile.join(".env"), "KEY=value\n").unwrap();
    let archive = temporary.path().join("external.zip");
    let backup = cli_with_home(
        &source,
        &source_home,
        &["backup", "--output", archive.to_str().unwrap()],
    );
    assert!(backup.status.success(), "{}", stderr(&backup));
    let text = stdout(&backup);
    assert!(
        text.contains("Included 1 memory-provider file(s)"),
        "{text}"
    );
    assert!(
        text.contains("Skipped 1 memory-provider path(s) outside your home directory"),
        "{text}"
    );

    let destination = temporary.path().join("destination");
    let destination_profile = destination.join("profiles/coder");
    std::fs::create_dir_all(&destination_profile).unwrap();
    std::fs::write(destination_profile.join("config.yaml"), "model: {}\n").unwrap();
    let destination_home = temporary.path().join("destination-home");
    std::fs::create_dir_all(&destination_home).unwrap();
    let restored = cli_with_home(
        &destination,
        &destination_home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert_eq!(
        std::fs::read_to_string(destination_home.join(".honcho/config.json")).unwrap(),
        "{\"peer\":\"source\"}"
    );
    assert!(!destination_home.join("leak.json").exists());
    assert!(
        std::fs::read_to_string(destination_profile.join("config.yaml"))
            .unwrap()
            .contains("external")
    );
}

#[cfg(unix)]
#[test]
fn full_backup_restores_symlinks_and_file_modes() {
    use std::os::unix::fs::PermissionsExt;
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let profile = seed(&state);
    std::fs::remove_file(profile.join("sessions.sqlite3")).unwrap();
    std::fs::create_dir_all(profile.join("bin")).unwrap();
    std::fs::create_dir_all(profile.join("skills/demo")).unwrap();
    std::fs::write(profile.join("skills/demo/SKILL.md"), "# Demo\n").unwrap();
    let tool = profile.join("bin/tool");
    std::fs::write(&tool, "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("demo/SKILL.md", profile.join("skills/link.md")).unwrap();
    let archive = temporary.path().join("metadata.zip");
    let backup = cli(&state, &["backup", "--output", archive.to_str().unwrap()]);
    assert!(backup.status.success(), "{}", stderr(&backup));

    std::fs::remove_file(&tool).unwrap();
    std::fs::remove_file(profile.join("skills/link.md")).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: changed\n").unwrap();
    let restored = cli(&state, &["import", archive.to_str().unwrap(), "--force"]);
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert!(
        std::fs::symlink_metadata(profile.join("skills/link.md"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_link(profile.join("skills/link.md")).unwrap(),
        std::path::PathBuf::from("demo/SKILL.md")
    );
    assert_eq!(
        std::fs::read_to_string(profile.join("skills/link.md")).unwrap(),
        "# Demo\n"
    );
    assert_eq!(
        std::fs::metadata(&tool).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn backup_lock_and_restore_reservation_reject_concurrent_work() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model: old\n").unwrap();
    std::fs::write(state.join(".env"), "KEY=value\n").unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let backup_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join(".backup.lock"))
        .unwrap();
    backup_lock.try_lock().unwrap();
    let blocked = cli_plain_home(&state, &home, &["backup", "--quick"]);
    assert!(!blocked.status.success());
    assert!(
        stderr(&blocked).contains("another Hermes backup is already running"),
        "{}",
        stderr(&blocked)
    );
    backup_lock.unlock().unwrap();
    let quick = cli_plain_home(&state, &home, &["backup", "--quick"]);
    assert!(quick.status.success(), "{}", stderr(&quick));

    let archive = temporary.path().join("restore.zip");
    std::fs::write(
        &archive,
        stored_zip(&[("config.yaml", b"model: new\n"), (".env", b"KEY=new\n")]),
    )
    .unwrap();
    let gateway_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("gateway.lock"))
        .unwrap();
    gateway_lock.try_lock().unwrap();
    let refused = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(!refused.status.success());
    let message = stderr(&refused);
    assert!(
        message.contains("Import refused; no files restored"),
        "{message}"
    );
    assert!(
        message.contains("Gateway runtime already owns profile"),
        "{message}"
    );
    assert!(
        std::fs::read_to_string(state.join("config.yaml"))
            .unwrap()
            .contains("old")
    );
    gateway_lock.unlock().unwrap();
    let restored = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert!(
        std::fs::read_to_string(state.join("config.yaml"))
            .unwrap()
            .contains("new")
    );
}

#[test]
fn manifestless_auth_restore_merges_live_single_use_oauth_grants() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let live = serde_json::json!({
        "version": 1,
        "providers": {
            "openai-codex": {
                "tokens": {
                    "access_token": "access-rotated",
                    "refresh_token": "refresh-rotated"
                }
            }
        },
        "credential_pool": {
            "openai-codex": [{
                "id": "shared",
                "auth_type": "oauth",
                "priority": 0,
                "source": "manual",
                "access_token": "access-rotated",
                "refresh_token": "refresh-rotated"
            }],
            "openrouter": [{
                "id": "static",
                "auth_type": "api_key",
                "priority": 0,
                "api_key": "live-static"
            }]
        }
    });
    std::fs::write(state.join("auth.json"), live.to_string()).unwrap();
    let snapshot = serde_json::json!({
        "version": 1,
        "providers": {
            "openai-codex": {
                "tokens": {
                    "access_token": "access-spent",
                    "refresh_token": "refresh-spent"
                }
            }
        },
        "credential_pool": {
            "openai-codex": [{
                "id": "shared",
                "auth_type": "oauth",
                "priority": 0,
                "source": "manual",
                "access_token": "access-spent",
                "refresh_token": "refresh-spent"
            }],
            "openrouter": [{
                "id": "static",
                "auth_type": "api_key",
                "priority": 0,
                "api_key": "snapshot-static"
            }]
        }
    });
    let auth_bytes = serde_json::to_vec(&snapshot).unwrap();
    let archive = temporary.path().join("auth.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("config.yaml", b"model: {}\n"),
            ("auth.json", auth_bytes.as_slice()),
        ]),
    )
    .unwrap();
    let restored = cli_plain_home(
        &state,
        &home,
        &["import", archive.to_str().unwrap(), "--force"],
    );
    assert!(restored.status.success(), "{}", stderr(&restored));
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        after["credential_pool"]["openai-codex"][0]["refresh_token"],
        "refresh-rotated"
    );
    assert_eq!(
        after["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "refresh-rotated"
    );
    assert_eq!(
        after["credential_pool"]["openrouter"][0]["api_key"],
        "snapshot-static"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(state.join("auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn host_managed_root_dirs_and_runtime_sockets_are_excluded_and_not_imported() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let profile = seed_rich(&state);
    std::fs::create_dir_all(state.join("portal-recovery/snapshots")).unwrap();
    std::fs::write(
        state.join("portal-recovery/snapshots/last-ready.yaml"),
        "host: true\n",
    )
    .unwrap();
    std::fs::create_dir_all(state.join("lost+found")).unwrap();
    std::fs::write(state.join("lost+found/orphan.bin"), "orphan").unwrap();
    std::fs::create_dir_all(profile.join("portal-recovery")).unwrap();
    std::fs::write(profile.join("portal-recovery/notes.md"), "user").unwrap();
    std::fs::create_dir_all(profile.join("runtime/provider-plugins/abc")).unwrap();
    std::fs::write(
        profile.join("runtime/provider-plugins/abc/snapshot.bin"),
        "x",
    )
    .unwrap();
    std::fs::write(profile.join("gateway.sock.path"), "/tmp/sock").unwrap();
    std::fs::write(profile.join("bws_cache.json"), "{}").unwrap();

    let archive = temporary.path().join("host-dirs.zip");
    let backup = cli_plain_home(
        &state,
        &home,
        &["backup", "--output", archive.to_str().unwrap()],
    );
    assert!(backup.status.success(), "{}", stderr(&backup));
    let bytes = std::fs::read(&archive).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(!text.contains("portal-recovery/snapshots"), "{text}");
    assert!(!text.contains("lost+found/orphan"), "{text}");
    assert!(
        text.contains("profiles/coder/portal-recovery/notes.md"),
        "{text}"
    );
    assert!(!text.contains("provider-plugins"), "{text}");
    assert!(!text.contains("gateway.sock.path"), "{text}");
    assert!(!text.contains("bws_cache.json"), "{text}");

    // An older archive that still carries host-managed root paths must not write them.
    let older = temporary.path().join("older.zip");
    std::fs::write(
        &older,
        stored_zip(&[
            ("config.yaml", b"model: {}\n"),
            ("portal-recovery/portal-selected-model", b"from-archive\n"),
            ("lost+found/from-archive.bin", b"from-archive\n"),
            ("profiles/work/portal-recovery/notes.md", b"user content\n"),
        ]),
    )
    .unwrap();
    std::fs::create_dir_all(state.join("portal-recovery")).unwrap();
    std::fs::write(
        state.join("portal-recovery/portal-selected-model"),
        "host\n",
    )
    .unwrap();
    let imported = cli_plain_home(
        &state,
        &home,
        &["import", older.to_str().unwrap(), "--force"],
    );
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert_eq!(
        std::fs::read_to_string(state.join("portal-recovery/portal-selected-model")).unwrap(),
        "host\n"
    );
    assert!(!state.join("lost+found/from-archive.bin").exists());
    assert_eq!(
        std::fs::read_to_string(state.join("profiles/work/portal-recovery/notes.md")).unwrap(),
        "user content\n"
    );
}

#[test]
fn keep_host_replaces_files_and_undo_point_removes_transfer_profiles() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(state.join("skills/cloud-only")).unwrap();
    std::fs::create_dir_all(state.join("memories")).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "# Provisioned by host\nmodel:\n  provider: nous\nnous:\n  guest: false\ndisplay:\n  skin: mono\n",
    )
    .unwrap();
    std::fs::write(
        state.join(".env"),
        "NOUS_API_KEY=DST-NOUS\nAPI_SERVER_KEY=DST-API\nOPENROUTER_API_KEY=DST-OR\n",
    )
    .unwrap();
    let host_auth = serde_json::json!({
        "version": 1,
        "active_provider": "nous",
        "providers": {
            "nous": {"access_token": "DST-NOUS"},
            "openai-codex": {"tokens": {"access_token": "DST-CODEX"}}
        }
    });
    std::fs::write(state.join("auth.json"), host_auth.to_string()).unwrap();
    std::fs::write(state.join("SOUL.md"), "cloud persona\n").unwrap();
    std::fs::write(state.join("memories/MEMORY.md"), "cloud memory\n").unwrap();
    std::fs::write(state.join("skills/cloud-only/SKILL.md"), "# cloud\n").unwrap();
    let src_auth = serde_json::json!({
        "version": 1,
        "active_provider": "openrouter",
        "providers": {
            "nous": {"access_token": "SRC-NOUS"},
            "anthropic": {"access_token": "SRC-ANT"}
        }
    });
    let src_auth_bytes = serde_json::to_vec(&src_auth).unwrap();
    let archive = temporary.path().join("source.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            (
                "config.yaml",
                b"# source agent\nmodel:\n  provider: openrouter\ndisplay:\n  skin: ares\n",
            ),
            ("SOUL.md", b"source persona\n"),
            ("memories/MEMORY.md", b"source memory\n"),
            ("skills/mine/SKILL.md", b"# mine\n"),
            ("profiles/writer/config.yaml", b"display:\n  skin: ares\n"),
            ("auth.json", src_auth_bytes.as_slice()),
        ]),
    )
    .unwrap();
    let imported = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
        ],
    );
    assert!(imported.status.success(), "{}", stderr(&imported));
    let output = stdout(&imported);
    assert!(output.contains("Undo point:"), "{output}");
    assert!(
        output.contains("Removed 1 file(s) the backup does not have."),
        "{output}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "source persona\n"
    );
    assert!(!state.join("skills/cloud-only").exists());
    assert!(state.join("profiles/writer/config.yaml").is_file());
    assert!(!state.join("backups/.transfer-unfinished").exists());
    let undo_points: Vec<PathBuf> = std::fs::read_dir(state.join("backups"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("pre-transfer-"))
        })
        .collect();
    assert_eq!(undo_points.len(), 1);
    let auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["providers"]["nous"]["access_token"], "DST-NOUS");
    assert_eq!(auth["providers"]["anthropic"]["access_token"], "SRC-ANT");
    assert!(auth["providers"].get("openai-codex").is_none());

    let undo = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            undo_points[0].to_str().unwrap(),
            "--force",
            "--keep-host",
        ],
    );
    assert!(undo.status.success(), "{}", stderr(&undo));
    assert!(
        stdout(&undo).contains("Removed profile writer (the transfer brought it)."),
        "{}",
        stdout(&undo)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "cloud persona\n"
    );
    assert!(state.join("skills/cloud-only/SKILL.md").is_file());
    assert!(!state.join("skills/mine").exists());
    assert!(!state.join("profiles/writer").exists());
    assert!(state.join("profiles/.deleted/writer").is_file());
    assert_eq!(
        std::fs::read_to_string(state.join("config.yaml")).unwrap(),
        "# Provisioned by host\nmodel:\n  provider: nous\nnous:\n  guest: false\ndisplay:\n  skin: mono\n"
    );
    let restored_auth: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        restored_auth["providers"]["openai-codex"]["tokens"]["access_token"],
        "DST-CODEX"
    );
}

#[cfg(unix)]
#[test]
fn keep_host_replaces_profile_files_and_prunes_only_archive_profiles() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model: host\n").unwrap();
    std::fs::write(
        state.join(".env"),
        "NOUS_API_KEY=HOST\nOPENROUTER_API_KEY=DROP-ME\n",
    )
    .unwrap();
    std::fs::create_dir_all(state.join("profiles/writer/logs")).unwrap();
    std::fs::write(state.join("profiles/writer/config.yaml"), "display: old\n").unwrap();
    std::fs::write(state.join("profiles/writer/stale.txt"), "stale\n").unwrap();
    std::fs::write(state.join("profiles/writer/logs/keep.log"), "log\n").unwrap();
    std::fs::create_dir_all(state.join("profiles/keep")).unwrap();
    std::fs::write(state.join("profiles/keep/config.yaml"), "model: keep\n").unwrap();
    let archive = temporary.path().join("source.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("config.yaml", b"display:\n  skin: ares\n"),
            ("profiles/writer/config.yaml", b"display:\n  skin: source\n"),
        ]),
    )
    .unwrap();
    let imported = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
        ],
    );
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert!(
        stdout(&imported).contains("Removed 1 file(s) the backup does not have."),
        "{}",
        stdout(&imported)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("profiles/writer/config.yaml")).unwrap(),
        "display:\n  skin: source\n"
    );
    assert!(!state.join("profiles/writer/stale.txt").exists());
    assert!(state.join("profiles/writer/logs/keep.log").is_file());
    assert!(state.join("profiles/keep/config.yaml").is_file());
    // Root .env absent from the archive keeps only host-owned names.
    assert_eq!(
        std::fs::read_to_string(state.join(".env")).unwrap(),
        "NOUS_API_KEY=HOST\n"
    );
}

#[cfg(unix)]
#[test]
fn keep_host_messaging_off_uses_archive_env_not_host_env() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "model: host\n").unwrap();
    std::fs::write(state.join(".env"), "DISCORD_BOT_TOKEN=HOST-ONLY\n").unwrap();
    let archive = temporary.path().join("source.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            (
                "config.yaml",
                b"platforms:\n  telegram:\n    enabled: true\n    token: T\n",
            ),
            ("README.md", b"source\n"),
        ]),
    )
    .unwrap();
    let imported = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
            "--messaging-off",
        ],
    );
    assert!(imported.status.success(), "{}", stderr(&imported));
    let text = stdout(&imported);
    assert!(text.contains("Messaging switched off: Telegram"), "{text}");
    assert!(!text.contains("Discord"), "{text}");
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(state.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        config["platforms"]["telegram"]["enabled"],
        serde_json::json!(false)
    );
    assert!(config["platforms"].get("discord").is_none(), "{config}");
}

#[cfg(unix)]
#[test]
fn keep_host_refuses_linked_folder_before_any_write() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("state");
    let home = temporary.path().join("home");
    std::fs::create_dir_all(state.join("skills")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(state.join("config.yaml"), "model: host\n").unwrap();
    std::fs::write(state.join("SOUL.md"), "cloud\n").unwrap();
    let outside = temporary.path().join("outside-skills");
    std::fs::create_dir_all(outside.join("precious")).unwrap();
    std::fs::write(outside.join("precious/SKILL.md"), "# precious\n").unwrap();
    std::fs::remove_dir(state.join("skills")).unwrap();
    std::os::unix::fs::symlink(&outside, state.join("skills")).unwrap();
    let archive = temporary.path().join("source.zip");
    std::fs::write(
        &archive,
        stored_zip(&[
            ("config.yaml", b"model: source\n"),
            ("skills/new/SKILL.md", b"# new\n"),
        ]),
    )
    .unwrap();
    let refused = cli_plain_home(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--keep-host",
        ],
    );
    assert!(!refused.status.success());
    let error = stderr(&refused);
    assert!(error.contains("skills is a linked folder"), "{error}");
    assert_eq!(
        std::fs::read_to_string(outside.join("precious/SKILL.md")).unwrap(),
        "# precious\n"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("SOUL.md")).unwrap(),
        "cloud\n"
    );
    assert!(!state.join("backups").exists());
}
