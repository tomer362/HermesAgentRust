use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, home: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

fn cli_profile(state: &Path, home: &Path, profile: &str, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg(profile)
        .args(arguments)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join("AppData/Roaming"))
        .env("HERMES_S6_SCANDIR", home.join("s6"))
        .env("HERMES_SYSTEMD_SYSTEM_DIR", home.join("system-systemd"))
        .env_remove("HERMES_MANAGED")
        .env_remove("HERMES_MANAGED_DIR")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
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

#[test]
fn release_version_stamp_update_identity_and_candidate_checks() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(
        state.join("config.yaml"),
        "# keep\nmodel:\n  default: test\n",
    )
    .unwrap();

    // release version reads the install stamp first.
    let release_root = temporary.path().join("release-root");
    std::fs::create_dir_all(&release_root).unwrap();
    let commit = "abcdef1234567890abcdef1234567890abcdef12";
    std::fs::write(
        release_root.join("install-stamp.json"),
        serde_json::json!({
            "schemaVersion": 2,
            "commit": commit,
            "commitDate": 1700000000,
            "branch": "main",
            "source": "ci",
            "updateMechanism": "self",
            "baseVersion": "0.19.0",
            "displayVersion": "0.19.0+3.gabcdef1",
            "distance": 3,
            "distribution": "docker",
            "dirty": false
        })
        .to_string(),
    )
    .unwrap();
    let version = cli(
        &state,
        &home,
        &[
            "release",
            "version",
            "--root",
            release_root.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(version.status.success(), "{}", stderr(&version));
    let parsed: serde_json::Value = serde_json::from_str(stdout(&version).trim()).unwrap();
    assert_eq!(parsed["base_version"], "0.19.0");
    assert_eq!(parsed["display_version"], "0.19.0+3");
    assert_eq!(parsed["commit"], commit);
    assert_eq!(parsed["source"], "ci");
    assert_eq!(parsed["distribution"], "docker");
    assert_eq!(parsed["code_identity"]["short_sha"], "abcdef12");

    // resolve next version from published head.
    let next = cli(
        &state,
        &home,
        &[
            "release",
            "next-version",
            "--published",
            "0.21.5",
            "--bump",
            "minor",
            "--json",
        ],
    );
    assert!(next.status.success(), "{}", stderr(&next));
    let next_json: serde_json::Value = serde_json::from_str(stdout(&next).trim()).unwrap();
    assert_eq!(next_json["version"], "0.22.0");

    // update --install-id and --set-channel persist the record keyed by the install path.
    let install = temporary.path().join("install");
    std::fs::create_dir_all(&install).unwrap();
    let install_arg = install.to_str().unwrap();
    let id = cli(
        &state,
        &home,
        &["update", "--install-id", "--install-dir", install_arg],
    );
    assert!(id.status.success(), "{}", stderr(&id));
    let id = stdout(&id).trim().to_owned();
    assert_eq!(id.len(), 16, "{id}");
    assert!(id.chars().all(|character| character.is_ascii_hexdigit()));

    let set = cli(
        &state,
        &home,
        &[
            "update",
            "--set-channel",
            "canary",
            "--install-dir",
            install_arg,
        ],
    );
    assert!(set.status.success(), "{}", stderr(&set));
    assert!(stdout(&set).contains(&format!("Update channel for {id}: canary")));
    let config_text = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    assert!(config_text.starts_with("# keep\n"), "{config_text}");
    let config = hermes_config::document::parse_document(&config_text).unwrap();
    assert_eq!(config["update"]["installs"][&id]["channel"], "canary");
    assert_eq!(config["model"]["default"], "test");

    let invalid = cli(
        &state,
        &home,
        &[
            "update",
            "--set-channel",
            "Bad Name",
            "--install-dir",
            install_arg,
        ],
    );
    assert_eq!(invalid.status.code(), Some(2));
    assert!(
        stderr(&invalid).contains("Invalid channel name"),
        "{}",
        stderr(&invalid)
    );

    // release verify-candidate validates local receipts (and rejects traversal/tamper).
    let candidate_root = temporary.path().join("candidate");
    std::fs::create_dir_all(&candidate_root).unwrap();
    let payload = b"candidate-bytes";
    std::fs::write(candidate_root.join("Hermes.zip"), payload).unwrap();
    let sha = sha256_hex(payload);
    let manifest = serde_json::json!({
        "schema": 2,
        "tag": "v0.19.0",
        "commit": commit,
        "archive": "v0.19.0",
        "files": [{
            "path": "Hermes.zip",
            "url": "https://example.com/releases/tag/v0.19.0/Hermes.zip",
            "size": payload.len(),
            "sha256": sha
        }],
        "packages": [{
            "platform": "macos",
            "arch": "arm64",
            "tag": "v0.19.0",
            "commit": commit,
            "artifact": {
                "url": "https://example.com/releases/tag/v0.19.0/Hermes.zip",
                "sha256": sha
            }
        }]
    });
    let manifest_path = candidate_root.join("release-candidates.json");
    std::fs::write(&manifest_path, manifest.to_string()).unwrap();
    let verified = cli(
        &state,
        &home,
        &[
            "release",
            "verify-candidate",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--root",
            candidate_root.to_str().unwrap(),
            "--public-base",
            "https://example.com",
            "--json",
        ],
    );
    assert!(verified.status.success(), "{}", stderr(&verified));
    let verified_json: serde_json::Value = serde_json::from_str(stdout(&verified).trim()).unwrap();
    assert_eq!(verified_json["files"], 1);
    assert_eq!(verified_json["packages"], 1);
    std::fs::write(candidate_root.join("Hermes.zip"), b"tampered").unwrap();
    let rejected = cli(
        &state,
        &home,
        &[
            "release",
            "verify-candidate",
            "--manifest",
            manifest_path.to_str().unwrap(),
            "--root",
            candidate_root.to_str().unwrap(),
            "--public-base",
            "https://example.com",
        ],
    );
    assert!(!rejected.status.success());
}

#[test]
fn import_messaging_off_switches_bots_off_and_requires_keep_host() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("config.yaml"), "display:\n  skin: mono\n").unwrap();
    let archive = temporary.path().join("source.zip");
    let zip = stored_zip(&[
        (
            "config.yaml",
            b"model:\n  default: x/y\nplatforms:\n  telegram:\n    enabled: true\n    token: TG-TOKEN\n",
        ),
        ("profiles/demo/.env", b"DISCORD_BOT_TOKEN=DC-TOKEN\n"),
    ]);
    std::fs::write(&archive, zip).unwrap();

    let missing_keep_host = cli(
        &state,
        &home,
        &[
            "import",
            archive.to_str().unwrap(),
            "--force",
            "--messaging-off",
        ],
    );
    assert!(!missing_keep_host.status.success());
    assert!(
        format!(
            "{}{}",
            stdout(&missing_keep_host),
            stderr(&missing_keep_host)
        )
        .contains("--messaging-off needs --keep-host"),
        "{}{}",
        stdout(&missing_keep_host),
        stderr(&missing_keep_host)
    );

    let imported = cli(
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
    assert!(
        text.contains("Messaging switched off: Telegram, Discord"),
        "{text}"
    );
    assert!(text.contains("root: Telegram"), "{text}");
    assert!(text.contains("profile demo: Discord"), "{text}");
    let config_text = std::fs::read_to_string(state.join("config.yaml")).unwrap();
    let config = hermes_config::document::parse_document(&config_text).unwrap();
    assert_eq!(
        config["platforms"]["telegram"]["enabled"],
        serde_json::json!(false)
    );
    assert_eq!(
        config["platforms"]["telegram"]["token"],
        serde_json::json!("TG-TOKEN")
    );
    let profile_config = hermes_config::document::parse_document(
        &std::fs::read_to_string(state.join("profiles/demo/config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        profile_config["platforms"]["discord"]["enabled"],
        serde_json::json!(false)
    );
}

#[test]
fn gateway_force_unit_path_and_migrate_legacy_dry_run() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    let state = temporary.path().join("home-state");
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: test\n").unwrap();
    let unit_dir = home.join(".config/systemd/user");
    std::fs::create_dir_all(&unit_dir).unwrap();
    let unit_path = unit_dir.join("hermes-gateway-coder.service");
    std::fs::write(
        &unit_path,
        "[Service]\nEnvironment=\"HERMES_HOME=/somewhere/else\"\n",
    )
    .unwrap();

    let refused = cli_profile(
        &state,
        &home,
        "coder",
        &["gateway", "install", "--dry-run", "--backend", "systemd"],
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("Refusing to modify"),
        "{}",
        stderr(&refused)
    );
    let repointed = cli_profile(
        &state,
        &home,
        "coder",
        &[
            "gateway",
            "install",
            "--dry-run",
            "--backend",
            "systemd",
            "--force-unit-path",
        ],
    );
    assert!(repointed.status.success(), "{}", stderr(&repointed));
    assert!(
        stdout(&repointed).contains("Dry run: no files or commands changed."),
        "{}",
        stdout(&repointed)
    );

    let legacy = unit_dir.join("hermes.service");
    std::fs::write(
        &legacy,
        "[Service]\nExecStart=/usr/bin/hermes gateway run\n",
    )
    .unwrap();
    let planned = cli_profile(
        &state,
        &home,
        "coder",
        &["gateway", "migrate-legacy", "--dry-run", "--json"],
    );
    assert!(planned.status.success(), "{}", stderr(&planned));
    let value: serde_json::Value = serde_json::from_str(stdout(&planned).trim()).unwrap();
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["units"][0]["name"], "hermes.service");
    let steps = value["plans"][0]["steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|step| {
            step["kind"] == "run"
                && step["program"] == "systemctl"
                && step["args"].as_array().is_some_and(|args| {
                    args.contains(&serde_json::json!("--user"))
                        && args.contains(&serde_json::json!("stop"))
                        && args.contains(&serde_json::json!("hermes.service"))
                })
        }),
        "{value}"
    );
    assert!(legacy.is_file(), "dry-run must not remove the unit");
}

#[test]
fn release_stamp_and_verify_bootstrap_cli_round_trip() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let repo = temporary.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let stamp_path = repo.join("install-stamp.json");
    let commit = "abcdef1234567890abcdef1234567890abcdef12";
    let generated = cli(
        &state,
        &home,
        &[
            "release",
            "stamp",
            "--root",
            repo.to_str().unwrap(),
            "--output",
            stamp_path.to_str().unwrap(),
            "--update-mechanism",
            "self",
            "--commit",
            commit,
            "--branch",
            "main",
            "--base-version",
            "0.19.0",
            "--built-at",
            "2026-01-01T00:00:00+00:00",
            "--json",
        ],
    );
    assert!(generated.status.success(), "{}", stderr(&generated));
    let stamp: serde_json::Value = serde_json::from_str(stdout(&generated).trim()).unwrap();
    assert_eq!(stamp["commit"], commit);
    assert_eq!(stamp["baseVersion"], "0.19.0");
    assert_eq!(stamp["updateMechanism"], "self");

    // Invalid bootstrap stamp reports FAIL lines and exit 1 without needing git.
    let bootstrap = temporary.path().join(".hermes-bootstrap-complete");
    std::fs::write(
        &bootstrap,
        serde_json::json!({
            "schemaVersion": 2,
            "pinnedCommit": "nope",
            "completedAt": "2026-01-01T00:00:00"
        })
        .to_string(),
    )
    .unwrap();
    let verify = cli(
        &state,
        &home,
        &[
            "release",
            "verify-bootstrap",
            "--stamp",
            bootstrap.to_str().unwrap(),
            "--repo",
            repo.to_str().unwrap(),
        ],
    );
    assert_eq!(verify.status.code(), Some(1));
    let errors = stderr(&verify);
    assert!(errors.contains("FAIL: schemaVersion"), "{errors}");
    assert!(errors.contains("FAIL: pinnedCommit"), "{errors}");
}

#[test]
fn release_git_status_and_admission_are_read_only() {
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let state = temporary.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let repo = temporary.path().join("non-git");
    std::fs::create_dir_all(&repo).unwrap();
    let status = cli(
        &state,
        &home,
        &[
            "release",
            "git-status",
            "--repo",
            repo.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(status.status.success(), "{}", stderr(&status));
    let value: serde_json::Value = serde_json::from_str(stdout(&status).trim()).unwrap();
    assert_eq!(value["official"], false);
    assert_eq!(value["fork"], false);
    assert_eq!(value["rescue_refs"], serde_json::json!([]));

    let sealed = temporary.path().join("sealed");
    std::fs::create_dir_all(&sealed).unwrap();
    std::fs::write(
        sealed.join("install-stamp.json"),
        r#"{"distribution":"nix"}"#,
    )
    .unwrap();
    let admission = cli(
        &state,
        &home,
        &[
            "release",
            "admission",
            "--project-root",
            sealed.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(admission.status.code(), Some(2));
    let value: serde_json::Value = serde_json::from_str(stdout(&admission).trim()).unwrap();
    assert_eq!(value["refusal"]["code"], "nix");
}
