#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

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

/// Run the CLI with no ambient git identity, as on CI runners without a global git config.
#[cfg(unix)]
fn cli_without_git_identity(state: &Path, arguments: &[&str]) -> Output {
    let empty_config = state.join("empty.gitconfig");
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(&empty_config, "").unwrap();
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .env("GIT_CONFIG_GLOBAL", &empty_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("EMAIL")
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
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  provider: test\n  default: some-model\n",
    )
    .unwrap();
    profile
}

fn json_path(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy()).unwrap()
}

#[test]
fn checkpoints_status_reports_projects_and_legacy_archives() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let base = profile.join("checkpoints");
    let store = base.join("store");
    let projects = store.join("projects");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(store.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let live = temp.path().join("live-workdir");
    std::fs::create_dir_all(&live).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::fs::write(
        projects.join("abc123.json"),
        format!(
            "{{\"workdir\":{},\"last_touch\":{},\"created_at\":{}}}\n",
            json_path(&live),
            now - 3600.0,
            now - 7200.0
        ),
    )
    .unwrap();
    std::fs::write(
        projects.join("missing.json"),
        format!(
            "{{\"workdir\":{},\"last_touch\":{},\"created_at\":{}}}\n",
            json_path(&temp.path().join("gone")),
            now - 90.0,
            now - 90.0
        ),
    )
    .unwrap();

    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "bot@example.invalid"],
        vec!["config", "user.name", "Bot"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "init"],
        vec!["update-ref", "refs/hermes/abc123", "HEAD"],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(&store)
            .args(&args)
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    let legacy = base.join("legacy-20260101");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("blob"), vec![0u8; 2048]).unwrap();

    let output = cli(&state, &["checkpoints"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "Checkpoint base: {}",
            base.canonicalize().unwrap().display()
        )),
        "{text}"
    );
    assert!(text.contains("Projects:        2"), "{text}");
    assert!(text.contains("WORKDIR"), "{text}");
    assert!(text.contains("1h ago"), "{text}");
    assert!(text.contains("live"), "{text}");
    assert!(text.contains("orphan"), "{text}");
    assert!(text.contains("Legacy archives (1):"), "{text}");
    assert!(text.contains("legacy-20260101"), "{text}");

    let list = cli(&state, &["checkpoints", "list", "--limit", "1"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let text = stdout(&list);
    assert!(text.contains("Projects:        2"), "{text}");
}

#[test]
fn checkpoints_clear_legacy_and_clear_require_confirmation() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let base = profile.join("checkpoints");
    let legacy = base.join("legacy-1");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("blob"), b"legacy").unwrap();

    let refused = cli(&state, &["checkpoints", "clear-legacy"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stdout(&refused).contains("Aborted."),
        "{}",
        stdout(&refused)
    );
    assert!(legacy.is_dir());

    let cleared = cli(&state, &["checkpoints", "clear-legacy", "--force"]);
    assert!(cleared.status.success(), "{}", stderr(&cleared));
    assert!(
        stdout(&cleared).contains("Deleted 1 archive(s)"),
        "{}",
        stdout(&cleared)
    );
    assert!(!legacy.exists());

    let empty = cli(&state, &["checkpoints", "clear-legacy"]);
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("No legacy archives to clear."));

    let clear_refused = cli(&state, &["checkpoints", "clear"]);
    assert_eq!(clear_refused.status.code(), Some(1));
    assert!(
        stdout(&clear_refused).contains("Aborted."),
        "{}",
        stdout(&clear_refused)
    );
    assert!(base.is_dir());

    let clear = cli(&state, &["checkpoints", "clear", "-f"]);
    assert!(clear.status.success(), "{}", stderr(&clear));
    assert!(
        stdout(&clear).contains("Cleared. Reclaimed"),
        "{}",
        stdout(&clear)
    );
    assert!(!base.exists());

    let missing = cli(&state, &["checkpoints"]);
    assert!(missing.status.success(), "{}", stderr(&missing));
    let text = stdout(&missing);
    assert!(text.contains("Total size:      0 B"), "{text}");
    assert!(text.contains("Projects:        0"), "{text}");
}

/// A bare shared store (`store/HEAD`) with one empty commit referenced by each project ref.
#[cfg(unix)]
fn init_store(store: &Path, hashes: &[&str]) {
    std::fs::create_dir_all(store.join("projects")).unwrap();
    let git = |args: &[&str], input: Option<&str>| -> String {
        let mut command = Command::new("git");
        command
            .arg(format!("--git-dir={}", store.display()))
            .args(args)
            .env("GIT_AUTHOR_NAME", "Bot")
            .env("GIT_AUTHOR_EMAIL", "bot@example.invalid")
            .env("GIT_COMMITTER_NAME", "Bot")
            .env("GIT_COMMITTER_EMAIL", "bot@example.invalid")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        drop(child.stdin.take());
        let _ = input;
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q", "--bare"], None);
    let tree = git(&["mktree"], None);
    let commit = git(&["commit-tree", &tree, "-m", "init"], None);
    for hash in hashes {
        git(
            &["update-ref", &format!("refs/hermes/{hash}"), &commit],
            None,
        );
    }
}

/// Metadata as the checkpoint manager writes it, including the workdir's parent identity.
#[cfg(unix)]
fn write_meta(store: &Path, hash: &str, workdir: &Path, last_touch: f64) {
    use std::os::unix::fs::MetadataExt;
    let parent = std::fs::metadata(workdir.parent().unwrap()).unwrap();
    std::fs::write(
        store.join("projects").join(format!("{hash}.json")),
        format!(
            "{{\"workdir\":{},\"last_touch\":{},\"created_at\":{},\"workdir_parent_dev\":{},\"workdir_parent_ino\":{}}}\n",
            json_path(workdir),
            last_touch,
            last_touch,
            parent.dev(),
            parent.ino()
        ),
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn checkpoints_prune_removes_orphans_stale_projects_and_old_archives() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let base = profile.join("checkpoints");
    let store = base.join("store");
    let live = temp.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    init_store(&store, &["orphan1", "stale1", "fresh1"]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    write_meta(&store, "orphan1", &temp.path().join("gone"), now);
    write_meta(&store, "stale1", &live, now - 30.0 * 86_400.0);
    write_meta(&store, "fresh1", &live, now);
    let legacy = base.join("legacy-old");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("blob"), b"old").unwrap();
    let touched = Command::new("touch")
        .args(["-t", "202001010000", legacy.to_str().unwrap()])
        .status()
        .unwrap();
    assert!(touched.success());

    let refused = cli(&state, &["checkpoints", "prune"]);
    assert_eq!(refused.status.code(), Some(1));
    let text = stdout(&refused);
    assert!(
        text.contains("This will permanently delete 1 orphan"),
        "{text}"
    );
    assert!(text.contains("Aborted."), "{text}");
    assert!(store.join("projects/orphan1.json").exists());

    let output = cli(&state, &["checkpoints", "prune", "--force"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("Scanned:         3"), "{text}");
    assert!(text.contains("Deleted orphan:  1"), "{text}");
    assert!(text.contains("Deleted stale:   2"), "{text}");
    assert!(text.contains("Errors:          0"), "{text}");
    assert!(!store.join("projects/orphan1.json").exists());
    assert!(!store.join("projects/stale1.json").exists());
    assert!(store.join("projects/fresh1.json").exists());
    assert!(!legacy.exists());
    let refs = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["show-ref"])
        .output()
        .unwrap();
    let refs = String::from_utf8_lossy(&refs.stdout);
    assert!(!refs.contains("refs/hermes/orphan1"), "{refs}");
    assert!(!refs.contains("refs/hermes/stale1"), "{refs}");
    assert!(refs.contains("refs/hermes/fresh1"), "{refs}");

    let keep_state = temp.path().join("keep");
    let keep_profile = seed(&keep_state);
    let keep_base = keep_profile.join("checkpoints");
    let keep_store = keep_base.join("store");
    init_store(&keep_store, &["orphan2", "stale2"]);
    write_meta(&keep_store, "orphan2", &temp.path().join("gone2"), now);
    write_meta(&keep_store, "stale2", &live, now - 30.0 * 86_400.0);
    let keep = cli(&keep_state, &["checkpoints", "prune", "--keep-orphans"]);
    assert!(keep.status.success(), "{}", stderr(&keep));
    let text = stdout(&keep);
    assert!(text.contains("Deleted orphan:  0"), "{text}");
    assert!(text.contains("Deleted stale:   1"), "{text}");
    assert!(keep_store.join("projects/orphan2.json").exists());
    assert!(!keep_store.join("projects/stale2.json").exists());

    let empty_state = temp.path().join("empty");
    seed(&empty_state);
    let empty = cli(&empty_state, &["checkpoints", "prune", "--force"]);
    assert!(empty.status.success(), "{}", stderr(&empty));
    assert!(
        stdout(&empty).contains("Scanned:         0"),
        "{}",
        stdout(&empty)
    );
}

/// An orphan whose parent identity was never recorded is never classified as gone.
#[cfg(unix)]
#[test]
fn checkpoints_prune_keeps_orphans_without_a_recorded_parent_identity() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = profile.join("checkpoints").join("store");
    init_store(&store, &["orphan"]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::fs::write(
        store.join("projects/orphan.json"),
        format!(
            "{{\"workdir\":{},\"last_touch\":{now}}}\n",
            json_path(&temp.path().join("gone"))
        ),
    )
    .unwrap();
    let kept = cli(&state, &["checkpoints", "prune", "--force"]);
    assert!(kept.status.success(), "{}", stderr(&kept));
    assert!(
        stdout(&kept).contains("Deleted orphan:  0"),
        "{}",
        stdout(&kept)
    );
    assert!(store.join("projects/orphan.json").exists());
}

/// A commit on `refs/hermes/<hash>` whose tree holds one incompressible blob of `size` bytes.
#[cfg(unix)]
fn commit_blob(store: &Path, hash: &str, size: usize, seed: u8, parent: Option<&str>) -> String {
    use std::io::Write;
    let git = |args: &[&str], input: Option<&[u8]>| -> String {
        let mut child = Command::new("git")
            .arg(format!("--git-dir={}", store.display()))
            .args(args)
            .env("GIT_AUTHOR_NAME", "Bot")
            .env("GIT_AUTHOR_EMAIL", "bot@example.invalid")
            .env("GIT_COMMITTER_NAME", "Bot")
            .env("GIT_COMMITTER_EMAIL", "bot@example.invalid")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        if let Some(input) = input {
            stdin.write_all(input).unwrap();
        }
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let mut state = u64::from(seed) + 1;
    let data = (0..size)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect::<Vec<_>>();
    let blob = git(&["hash-object", "-w", "--stdin"], Some(&data));
    let tree = git(
        &["mktree"],
        Some(format!("100644 blob {blob}\tdata\n").as_bytes()),
    );
    let mut args = vec![
        "commit-tree".to_owned(),
        tree,
        "-m".to_owned(),
        format!("snap {seed}"),
    ];
    if let Some(parent) = parent {
        args.extend(["-p".to_owned(), parent.to_owned()]);
    }
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    let commit = git(&refs, None);
    git(
        &["update-ref", &format!("refs/hermes/{hash}"), &commit],
        None,
    );
    commit
}

#[cfg(unix)]
#[test]
fn checkpoints_prune_enforces_the_size_cap_by_dropping_oldest_snapshots() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = profile.join("checkpoints").join("store");
    init_store(&store, &[]);
    let live = temp.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let first = commit_blob(&store, "big", 600_000, 1, None);
    let second = commit_blob(&store, "big", 600_000, 2, Some(&first));
    commit_blob(&store, "big", 600_000, 3, Some(&second));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    write_meta(&store, "big", &live, now);

    let output = cli_without_git_identity(
        &state,
        &["checkpoints", "prune", "--force", "--max-size-mb", "1"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("Errors:          0"),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let count = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["rev-list", "--count", "refs/hermes/big"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "1");
    let identity = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["log", "-1", "--format=%an|%ae|%cn|%ce", "refs/hermes/big"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&identity.stdout).trim(),
        "Bot|bot@example.invalid|Bot|bot@example.invalid"
    );
}

#[cfg(unix)]
#[test]
fn checkpoints_prune_reports_a_busy_store() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let base = profile.join("checkpoints");
    init_store(&base.join("store"), &[]);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(profile.join(".checkpoints.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let busy = cli(&state, &["checkpoints", "prune", "--force"]);
    assert!(
        stdout(&busy).contains("Errors:          1"),
        "{}",
        stdout(&busy)
    );
    assert!(
        stderr(&busy).contains("checkpoint store is busy"),
        "{}",
        stderr(&busy)
    );
    let clear = cli(&state, &["checkpoints", "clear", "--force"]);
    assert_eq!(clear.status.code(), Some(2));
    assert!(base.exists());
}

#[cfg(unix)]
#[test]
fn checkpoints_prune_sweeps_stale_tmp_packs_inside_the_store() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = profile.join("checkpoints").join("store");
    init_store(&store, &[]);
    let pack = store.join("objects/pack");
    std::fs::create_dir_all(&pack).unwrap();
    let stale = pack.join("tmp_pack_abc");
    let fresh = pack.join("tmp_pack_new");
    let other = pack.join("pack-keep.pack");
    for file in [&stale, &fresh, &other] {
        std::fs::write(file, b"x").unwrap();
    }
    for file in [&stale, &other] {
        assert!(
            Command::new("touch")
                .args(["-t", "202001010000"])
                .arg(file)
                .status()
                .unwrap()
                .success()
        );
    }
    // The sweep is skipped while any git process runs (other tests do), so retry.
    for _ in 0..50 {
        let output = cli(&state, &["checkpoints", "prune", "--force"]);
        assert!(output.status.success(), "{}", stderr(&output));
        if !stale.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let git_running = Command::new("pgrep")
        .arg(r"^git(-.*|\.exe)?$")
        .output()
        .map_or(true, |output| output.status.code() != Some(1));
    if git_running && stale.exists() {
        // A host git process (the sweep fails closed) keeps the debris; nothing to assert.
        return;
    }
    assert!(!stale.exists());
    assert!(fresh.exists());
    assert!(other.exists());
}

/// The checkpoint manager's store is readable by `hermes checkpoints` and its orphan prune
/// removes both the project ref and the per-session metadata refs.
#[cfg(unix)]
#[test]
fn checkpoints_cli_reports_and_prunes_manager_created_store() {
    let git_ok = Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !git_ok {
        return;
    }
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let project = temp.path().join("managed-project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("app.txt"), "hello\n").unwrap();
    let manager = hermes_tools::checkpoints::CheckpointManager::from_profile(
        &profile,
        hermes_tools::checkpoints::CheckpointSettings {
            enabled: true,
            ..hermes_tools::checkpoints::CheckpointSettings::default()
        },
        Some("cli-session"),
    );
    manager.begin_turn();
    assert!(manager.ensure_checkpoint(&project.to_string_lossy(), "before write_file"));
    let hash = hermes_tools::checkpoints::project_hash(&project);
    let status = cli(&state, &["checkpoints"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let text = stdout(&status);
    assert!(text.contains("Projects:        1"), "{text}");
    assert!(text.contains("managed-project"), "{text}");
    assert!(text.contains("live"), "{text}");

    let store = profile.join("checkpoints").join("store");
    let meta_refs_before = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["for-each-ref", "--format=%(refname)", "refs/hermes-meta"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&meta_refs_before.stdout)
            .trim()
            .is_empty()
    );

    std::fs::remove_dir_all(&project).unwrap();
    let pruned = cli(&state, &["checkpoints", "prune", "--force"]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    let text = stdout(&pruned);
    assert!(text.contains("Deleted orphan:  1"), "{text}");
    assert!(
        !profile
            .join("checkpoints/store/projects")
            .join(format!("{hash}.json"))
            .exists()
    );
    let refs = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["for-each-ref", "--format=%(refname)", "refs/hermes"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&refs.stdout).contains(&hash),
        "{}",
        String::from_utf8_lossy(&refs.stdout)
    );
    let meta_refs = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(["for-each-ref", "--format=%(refname)", "refs/hermes-meta"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&meta_refs.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&meta_refs.stdout)
    );
}
