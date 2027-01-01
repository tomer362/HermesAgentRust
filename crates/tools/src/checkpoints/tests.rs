use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use hermes_runtime::clock::FakeClock;

use super::*;

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn enabled(settings: CheckpointSettings) -> CheckpointSettings {
    CheckpointSettings {
        enabled: true,
        ..settings
    }
}

fn git(store: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn try_git(store: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg(format!("--git-dir={}", store.display()))
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn snapshot_files(store: &Path, project: &Path) -> Vec<String> {
    let reference = format!("refs/hermes/{}", project_hash(project));
    let output = git(store, &["ls-tree", "-r", "--name-only", &reference]);
    output
        .lines()
        .map(str::to_owned)
        .filter(|line| !line.is_empty())
        .collect()
}

fn manager(profile: &Path, clock: Arc<FakeClock>) -> CheckpointManager {
    CheckpointManager::from_profile(
        profile,
        enabled(CheckpointSettings {
            max_snapshots: 10,
            max_file_size_mb: 1,
            ..CheckpointSettings::default()
        }),
        Some("session-1"),
    )
    .with_clock(clock)
}

#[test]
fn settings_parse_map_and_legacy_boolean_forms() {
    let defaults = CheckpointSettings::from_source("");
    assert!(!defaults.enabled);
    assert_eq!(defaults.max_snapshots, 20);
    assert_eq!(defaults.max_file_size_mb, 10);
    let bool_form = CheckpointSettings::from_source("checkpoints: true\n");
    assert!(bool_form.enabled);
    assert_eq!(bool_form.max_snapshots, 20);
    let map_form = CheckpointSettings::from_source(
        "checkpoints:\n  enabled: true\n  max_snapshots: 4\n  max_file_size_mb: 2\n  max_total_size_mb: 0\n",
    );
    assert!(map_form.enabled);
    assert_eq!(map_form.max_snapshots, 4);
    assert_eq!(map_form.max_file_size_mb, 2);
    assert_eq!(map_form.max_total_size_mb, 0);
}

#[test]
fn refs_resolve_list_numbers_hashes_and_short_out_of_range() {
    let rows = vec![
        CheckpointEntry {
            hash: "abcdef123456".into(),
            ..CheckpointEntry::default()
        },
        CheckpointEntry {
            hash: "1234abcd".into(),
            ..CheckpointEntry::default()
        },
    ];
    assert_eq!(resolve_checkpoint_ref(&rows, "2").unwrap(), "1234abcd");
    assert_eq!(resolve_checkpoint_ref(&rows, "abcdef").unwrap(), "abcdef");
    assert_eq!(resolve_checkpoint_ref(&rows, "1234").unwrap(), "1234");
    assert_eq!(resolve_checkpoint_ref(&rows, "0001").unwrap(), "0001");
    assert!(
        resolve_checkpoint_ref(&rows, "01")
            .unwrap_err()
            .contains("1-2")
    );
    assert!(
        resolve_checkpoint_ref(&rows, "9")
            .unwrap_err()
            .contains("1-2")
    );
    assert!(
        resolve_checkpoint_ref(&rows, "0")
            .unwrap_err()
            .contains("1-2")
    );
}

#[test]
fn creates_store_and_skips_ignored_large_and_own_store_files() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::create_dir_all(project.join("node_modules")).unwrap();
    fs::write(project.join("node_modules/dep.js"), "x").unwrap();
    fs::write(project.join(".env"), "SECRET=1\n").unwrap();
    fs::write(project.join("app.log"), "log\n").unwrap();
    fs::write(project.join("weights.bin"), vec![0u8; 1_500_000]).unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.25));
    let mgr = manager(&profile, clock);
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "initial"));
    let store = profile.join("checkpoints/store");
    assert!(store.join("HEAD").is_file());
    assert!(store.join("info/exclude").is_file());
    let files = snapshot_files(&store, &project);
    assert_eq!(files, ["src/main.rs"]);
    // A second snapshot with no changes is skipped, and a session/turn metadata ref exists.
    assert!(!mgr.ensure_checkpoint(&project.to_string_lossy(), "no change"));
    let entries = mgr.list_checkpoints(&project.to_string_lossy());
    assert_eq!(entries.len(), 1);
    let meta_ref = session_metadata_ref(&project_hash(&project), "session-1", 1);
    assert!(try_git(
        &store,
        &["rev-parse", "--verify", &format!("{meta_ref}^{{commit}}")]
    ));
    let metadata: serde_json::Value = serde_json::from_str(&git(
        &store,
        &["show", &format!("{meta_ref}:metadata.json")],
    ))
    .unwrap();
    assert_eq!(metadata["checkpoint"], entries[0].hash);
    assert_eq!(metadata["session_id"], "session-1");
    assert_eq!(metadata["turn"], 1);
    let body = git(&store, &["log", "-1", "--format=%B", &entries[0].hash]);
    assert!(body.contains(&format!("{TAKEN_AT_TRAILER}: 1700000000.250000")));
}

#[test]
fn store_inside_project_never_stages_itself() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("notes.md"), "one\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = CheckpointManager::new(
        home.join("checkpoints"),
        enabled(CheckpointSettings::default()),
    )
    .with_clock(clock);
    mgr.set_session_id("session-1");
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&home.to_string_lossy(), "first"));
    let store = home.join("checkpoints/store");
    assert_eq!(snapshot_files(&store, &home), ["notes.md"]);
    fs::write(home.join("notes.md"), "two\n").unwrap();
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&home.to_string_lossy(), "second"));
    let files = snapshot_files(&store, &home);
    assert_eq!(files, ["notes.md"]);
    assert!(files.iter().all(|path| !path.starts_with("checkpoints")));
}

#[test]
fn legacy_pre_v2_repos_are_archived_on_first_init() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let base = profile.join("checkpoints");
    let legacy = base.join("deadbeefcafebabe");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(legacy.join("HERMES_WORKDIR"), "/tmp/project\n").unwrap();
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("a.txt"), "a\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = manager(&profile, clock);
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "first"));
    assert!(!legacy.exists());
    let archives: Vec<PathBuf> = fs::read_dir(&base)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("legacy-"))
        })
        .collect();
    assert_eq!(archives.len(), 1);
    assert!(archives[0].join("deadbeefcafebabe/HEAD").is_file());
}

#[test]
fn max_snapshots_trims_history_and_marks_gc_pending() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = CheckpointManager::from_profile(
        &profile,
        enabled(CheckpointSettings {
            max_snapshots: 2,
            ..CheckpointSettings::default()
        }),
        None,
    )
    .with_clock(clock.clone());
    for index in 0..4 {
        fs::write(project.join("main.txt"), format!("v{index}\n")).unwrap();
        clock.advance(10.0);
        mgr.begin_turn();
        assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), &format!("step-{index}")));
    }
    let entries = mgr.list_checkpoints(&project.to_string_lossy());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].reason, "step-3");
    assert_eq!(entries[1].reason, "step-2");
    let store = profile.join("checkpoints/store");
    assert!(store.join(".gc-pending").exists());
    let count = git(
        &store,
        &[
            "rev-list",
            "--count",
            &format!("refs/hermes/{}", project_hash(&project)),
        ],
    );
    assert_eq!(count, "2");
}

#[test]
fn safe_restore_preserves_hand_edits_and_all_overwrites() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("a.txt"), "orig\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = manager(&profile, clock);
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "first"));
    let first = mgr.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    // Hermes writes both files: the ledger records their current hashes.
    fs::write(project.join("a.txt"), "v1\n").unwrap();
    fs::write(project.join("b.txt"), "new\n").unwrap();
    mgr.record_agent_write(&project.join("a.txt"));
    mgr.record_agent_write(&project.join("b.txt"));
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "second"));
    // The user hand-edits a.txt; b.txt still matches Hermes' last write.
    fs::write(project.join("a.txt"), "user\n").unwrap();
    let safe = mgr.restore(&project.to_string_lossy(), &first, None, true);
    assert!(safe.success, "{safe:?}");
    assert_eq!(safe.skipped_user_edits, Some(vec!["a.txt".to_owned()]));
    assert_eq!(safe.restored_files, Some(vec!["b.txt".to_owned()]));
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "user\n");
    assert!(!project.join("b.txt").exists());
    // The restore saved a pre-rollback snapshot (undo the undo).
    let entries = mgr.list_checkpoints(&project.to_string_lossy());
    assert!(entries[0].reason.contains("pre-rollback snapshot"));
    let all = mgr.restore(&project.to_string_lossy(), &first, None, false);
    assert!(all.success, "{all:?}");
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig\n");
    assert!(!project.join("b.txt").exists());
}

#[test]
fn safe_restore_keeps_oversize_files_absent_from_checkpoints() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("small.txt"), "small\n").unwrap();
    fs::write(project.join("big.bin"), vec![0u8; 1_500_000]).unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = manager(&profile, clock);
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "first"));
    let first = mgr.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    let files = snapshot_files(&profile.join("checkpoints/store"), &project);
    assert_eq!(files, ["small.txt"]);
    fs::write(project.join("big.bin"), vec![1u8; 1_500_000]).unwrap();
    mgr.record_agent_write(&project.join("big.bin"));
    let result = mgr.restore(&project.to_string_lossy(), &first, None, true);
    assert!(result.success, "{result:?}");
    assert_eq!(result.skipped_oversize, Some(vec!["big.bin".to_owned()]));
    assert!(project.join("big.bin").exists());
}

#[test]
fn single_file_restore_and_invalid_input_guards() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("a.txt"), "orig\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = manager(&profile, clock);
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "first"));
    let first = mgr.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    fs::write(project.join("a.txt"), "changed\n").unwrap();
    let restore = mgr.restore(&project.to_string_lossy(), &first, Some("a.txt"), true);
    assert!(restore.success, "{restore:?}");
    assert_eq!(restore.file.as_deref(), Some("a.txt"));
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig\n");
    let traversal = mgr.restore(&project.to_string_lossy(), &first, Some("../x"), false);
    assert!(!traversal.success);
    let bad = mgr.restore(&project.to_string_lossy(), "--all", None, false);
    assert!(!bad.success);
    assert!(bad.error.unwrap_or_default().contains("must not start"));
    let diff = mgr.diff(&project.to_string_lossy(), &first);
    assert!(diff.success, "{diff:?}");
    let missing = mgr.diff(&project.to_string_lossy(), "deadbeef");
    assert!(!missing.success);
}

#[test]
fn undo_hint_and_taken_at_use_fake_clock_without_sleeps() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("app.js"), "hello\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.25));
    let mgr = manager(&profile, clock.clone());
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&project.to_string_lossy(), "before edit"));
    let first = mgr.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    fs::write(project.join("app.js"), "edited\n").unwrap();
    fs::write(project.join("notes.md"), "new\n").unwrap();
    let files = undo_changed_files(&mgr, &project.to_string_lossy(), 1_700_000_000.0);
    assert_eq!(files, ["app.js", "notes.md"]);
    let since_later = undo_changed_files(&mgr, &project.to_string_lossy(), 1_700_000_100.0);
    assert!(since_later.is_empty());
    let hint = undo_hint_payload(
        Some(&mgr),
        &project.to_string_lossy(),
        Some(1_700_000_000.0),
    )
    .expect("hint");
    assert_eq!(hint.files, ["app.js", "notes.md"]);
    assert!(hint.text.contains("Files changed in the undone turns"));
    assert!(hint.text.contains("/rollback"));
    assert_eq!(
        checkpoint_taken_at(&mgr, &project.to_string_lossy(), &first),
        Some((1_700_000_000.25, true))
    );
    // No snapshot was taken after this time: no hint.
    assert!(
        undo_hint_payload(
            Some(&mgr),
            &project.to_string_lossy(),
            Some(1_700_000_100.0)
        )
        .is_none()
    );
    let mut many: Vec<String> = (0..10).map(|index| format!("f{index}.txt")).collect();
    let line = format_undo_rollback_hint(&many);
    assert!(line.contains("+2 more"), "{line}");
    many.truncate(1);
    assert!(format_undo_rollback_hint(&many).contains("f0.txt"));
}

#[test]
fn rollback_rewinds_only_the_turn_at_or_after_the_checkpoint() {
    let kept = vec![
        UndoMessageStamp {
            timestamp: Some(1_700_000_000.1),
            compaction_summary: false,
        },
        UndoMessageStamp {
            timestamp: Some(1_700_000_000.2),
            compaction_summary: false,
        },
    ];
    let maker = vec![
        UndoMessageStamp {
            timestamp: Some(1_700_000_000.3),
            compaction_summary: false,
        },
        UndoMessageStamp {
            timestamp: Some(1_700_000_000.7),
            compaction_summary: false,
        },
    ];
    let taken = Some((1_700_000_000.5, true));
    assert!(!rollback_rewinds_newest_turn(&kept, &[0], taken));
    assert!(rollback_rewinds_newest_turn(&maker, &[0], taken));
    assert!(!rollback_rewinds_newest_turn(
        &kept,
        &[0],
        Some((1_700_000_000.0, false))
    ));
    assert!(rollback_rewinds_newest_turn(
        &kept,
        &[0],
        Some((1_699_999_999.0, false))
    ));
    assert!(!rollback_rewinds_newest_turn(&kept, &[], taken));
    let mut with_summary = kept.clone();
    with_summary.push(UndoMessageStamp {
        timestamp: Some(1_700_000_001.0),
        compaction_summary: true,
    });
    assert!(!rollback_rewinds_newest_turn(
        &with_summary,
        &[0],
        Some((1_700_000_001.0, true))
    ));
}

#[test]
fn profile_rename_rekeys_history_refs_and_ledger() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let base = normalize_path(temp.path());
    let old_profile = base.join("profiles/old");
    let new_profile = base.join("profiles/new");
    let project = old_profile.join("project");
    let outside = base.join("outside");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(project.join("note.txt"), "before\n").unwrap();
    fs::write(outside.join("keep.txt"), "outside\n").unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let old_root = normalize_path(&old_profile);
    let old_project = normalize_path(&project);
    let old_outside = normalize_path(&outside);
    let mgr = manager(&old_profile, Arc::clone(&clock));
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&old_project.to_string_lossy(), "before rename"));
    let checkpoint = mgr.list_checkpoints(&old_project.to_string_lossy())[0]
        .hash
        .clone();
    fs::write(old_project.join("note.txt"), "after\n").unwrap();
    mgr.record_agent_write(&old_project.join("note.txt"));
    mgr.begin_turn();
    assert!(mgr.ensure_checkpoint(&old_outside.to_string_lossy(), "outside"));
    let outside_mgr_hash = project_hash(&old_outside);
    let outside_checkpoint = mgr.list_checkpoints(&old_outside.to_string_lossy())[0]
        .hash
        .clone();
    fs::create_dir_all(new_profile.parent().unwrap()).unwrap();
    fs::rename(&old_root, &new_profile).unwrap();
    let report = migrate_profile_checkpoint_projects(&old_root, &new_profile);
    assert_eq!(report.scanned, 2, "{report:?}");
    assert_eq!(report.migrated, 1, "{report:?}");
    assert_eq!(report.errors, 0, "{report:?}");
    let new_project = normalize_path(&new_profile.join("project"));
    let new_manager = manager(&new_profile, clock);
    let checkpoints = new_manager.list_checkpoints(&new_project.to_string_lossy());
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].hash, checkpoint);
    let store = new_profile.join("checkpoints/store");
    let old_hash = project_hash(&old_root.join("project"));
    let new_hash = project_hash(&new_project);
    assert!(try_git(
        &store,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/hermes/{new_hash}^{{commit}}")
        ]
    ));
    assert!(!try_git(
        &store,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/hermes/{old_hash}^{{commit}}")
        ]
    ));
    let old_meta_prefix = format!("refs/hermes-meta/{old_hash}");
    let new_meta_prefix = format!("refs/hermes-meta/{new_hash}");
    assert!(git(&store, &["for-each-ref", &old_meta_prefix]).is_empty());
    assert!(!git(&store, &["for-each-ref", &new_meta_prefix]).is_empty());
    let outside_entries = new_manager.list_checkpoints(&old_outside.to_string_lossy());
    assert_eq!(outside_entries.len(), 1);
    assert_eq!(outside_entries[0].hash, outside_checkpoint);
    assert_eq!(project_hash(&old_outside), outside_mgr_hash);
    let restored = new_manager.restore(&new_project.to_string_lossy(), &checkpoint, None, true);
    assert!(restored.success, "{restored:?}");
    assert_eq!(
        fs::read_to_string(new_project.join("note.txt")).unwrap(),
        "before\n"
    );
}

#[test]
fn dispatcher_hooks_take_pre_tool_checkpoints_and_record_writes() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("seed.txt"), "seed\n").unwrap();
    let workspace = crate::workspace::Workspace::open(&project, &profile.join("state")).unwrap();
    let clock = Arc::new(FakeClock::new(1_700_000_000.0));
    let mgr = Arc::new(manager(&profile, clock));
    let tools = crate::Tools::new(false, &[crate::Toolset::FILE], Some(workspace), &profile)
        .with_checkpoint_manager(Arc::clone(&mgr));
    tools.begin_turn();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let call = hermes_contracts::ToolCall {
            id: "c1".into(),
            name: "write_file".into(),
            arguments: serde_json::json!({"path": "a.txt", "content": "v1\n"}),
        };
        let output = hermes_runtime::ToolDispatcher::invoke(&tools, &call, &[])
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert!(value.get("error").is_none(), "{value}");
    });
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "v1\n");
    let entries = mgr.list_checkpoints(&project.to_string_lossy());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].reason, "before write_file");
    let checkpoint = entries[0].hash.clone();
    // A user edit to a file Hermes never wrote is preserved; the Hermes-created file is removed.
    fs::write(project.join("seed.txt"), "hand-edit\n").unwrap();
    let safe = mgr.restore(&project.to_string_lossy(), &checkpoint, None, true);
    assert!(safe.success, "{safe:?}");
    assert!(!project.join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(project.join("seed.txt")).unwrap(),
        "hand-edit\n"
    );
    let all = mgr.restore(&project.to_string_lossy(), &checkpoint, None, false);
    assert!(all.success, "{all:?}");
    assert_eq!(
        fs::read_to_string(project.join("seed.txt")).unwrap(),
        "seed\n"
    );
}

#[test]
fn container_backend_refusal_matches_upstream_wording_and_non_containers_pass() {
    for backend in ["docker", "MODAL", "daytona", "vercel_sandbox"] {
        let reason = super::unsupported_backend_reason(backend).expect("container refusal");
        assert!(
            reason.contains("belong to the container, not this host"),
            "{reason}"
        );
        assert!(reason.contains(&backend.to_ascii_lowercase()), "{reason}");
    }
    for backend in ["local", "ssh", ""] {
        assert!(super::unsupported_backend_reason(backend).is_none());
    }
    assert!(
        super::unsupported_backend_reason_from_config("terminal:\n  backend: docker\n").is_some()
    );
    assert!(
        super::unsupported_backend_reason_from_config("terminal:\n  backend: local\n").is_none()
    );
    assert!(super::unsupported_backend_reason_from_config("").is_none());
}
