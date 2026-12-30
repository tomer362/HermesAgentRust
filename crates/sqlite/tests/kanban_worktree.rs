use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use hermes_sqlite::{CompleteInput, GitOutput, GitRunner, KanbanActor, KanbanStore, NewTask};

#[derive(Default)]
struct FakeConfig {
    branch_exists: bool,
    dirty: bool,
    reachable: bool,
    fail_add: bool,
}

struct FakeGit {
    repo: PathBuf,
    config: Arc<Mutex<FakeConfig>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeGit {
    fn new(repo: &Path) -> (Self, Arc<Mutex<FakeConfig>>) {
        let config = Arc::new(Mutex::new(FakeConfig {
            reachable: true,
            ..FakeConfig::default()
        }));
        (
            Self {
                repo: repo.canonicalize().unwrap(),
                config: Arc::clone(&config),
                calls: Mutex::new(Vec::new()),
            },
            config,
        )
    }

    fn calls_with(&self, needle: &str) -> Vec<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|args| args.iter().any(|arg| arg == needle))
            .cloned()
            .collect()
    }
}

impl GitRunner for FakeGit {
    fn run(&self, cwd: Option<&Path>, args: &[String]) -> Result<GitOutput, String> {
        let mut recorded = args.to_vec();
        recorded.insert(0, format!("cwd={}", cwd.unwrap_or(Path::new("")).display()));
        self.calls.lock().unwrap().push(recorded);
        let cwd = cwd
            .unwrap_or(&self.repo)
            .canonicalize()
            .unwrap_or_else(|_| self.repo.clone());
        let within_repo = cwd.starts_with(&self.repo);
        let config = self.config.lock().unwrap();
        let strings: Vec<&str> = args.iter().map(String::as_str).collect();
        match strings.as_slice() {
            ["rev-parse", "--show-toplevel"] => {
                if within_repo {
                    Ok(GitOutput::ok(format!("{}\n", self.repo.display())))
                } else {
                    Ok(GitOutput::failed(128, "not a git repository"))
                }
            }
            ["rev-parse", "--path-format=absolute", "--git-common-dir"] => {
                if within_repo {
                    Ok(GitOutput::ok(format!(
                        "{}\n",
                        self.repo.join(".git").display()
                    )))
                } else {
                    Ok(GitOutput::failed(128, "not a git repository"))
                }
            }
            [
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
            ] => {
                if !within_repo {
                    return Ok(GitOutput::failed(128, "not a git repository"));
                }
                let common = self.repo.join(".git");
                let git_dir = if cwd == self.repo {
                    common.clone()
                } else {
                    cwd.join(".git")
                };
                Ok(GitOutput::ok(format!(
                    "{}\n{}\n",
                    git_dir.display(),
                    common.display()
                )))
            }
            ["branch", "--show-current"] => {
                let branch = cwd
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| format!("wt/{name}"))
                    .unwrap_or_default();
                Ok(GitOutput::ok(format!("{branch}\n")))
            }
            ["show-ref", "--verify", reference] => {
                if config.branch_exists && reference.starts_with("refs/heads/wt/") {
                    Ok(GitOutput::ok(format!("deadbeef {reference}\n")))
                } else {
                    Ok(GitOutput::failed(1, "not found"))
                }
            }
            ["worktree", "add", rest @ ..] => {
                if config.fail_add {
                    return Ok(GitOutput::failed(128, "fatal: worktree add refused"));
                }
                let target = if rest.first() == Some(&"-b") {
                    rest.get(2)
                } else {
                    rest.first()
                }
                .copied()
                .unwrap_or("");
                if !target.is_empty() {
                    std::fs::create_dir_all(target).unwrap();
                }
                Ok(GitOutput::ok(""))
            }
            ["status", "--porcelain"] => Ok(GitOutput::ok(if config.dirty {
                " M changed.txt\n"
            } else {
                ""
            })),
            ["branch", "-r", "--contains", "HEAD"] => Ok(GitOutput::ok(if config.reachable {
                "  origin/main\n"
            } else {
                ""
            })),
            ["worktree", "remove", target] => {
                let _ = std::fs::remove_dir_all(target);
                Ok(GitOutput::ok(""))
            }
            ["branch", "-D", _] => Ok(GitOutput::ok("")),
            _ => Ok(GitOutput::failed(
                128,
                format!("unsupported fake git args: {args:?}"),
            )),
        }
    }
}

fn store() -> (tempfile::TempDir, KanbanStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    (dir, store)
}

fn op() -> KanbanActor {
    KanbanActor::operator("operator")
}

fn worktree_task(path: Option<String>) -> NewTask {
    NewTask {
        title: "worktree work".to_owned(),
        assignee: "worker".to_owned(),
        workspace_kind: Some("worktree".to_owned()),
        workspace_path: path,
        ..NewTask::default()
    }
}

#[test]
fn worktree_workspace_anchors_persists_and_reuses_linked_checkout() {
    let (dir, store) = store();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let (git, config) = FakeGit::new(&repo);
    let task = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(repo.display().to_string())),
        )
        .unwrap()
        .task;
    let resolved = store
        .resolve_task_workspace_with_git("default", &task.id, None, &git)
        .unwrap();
    let expected = repo
        .canonicalize()
        .unwrap()
        .join(".worktrees")
        .join(&task.id);
    assert_eq!(
        resolved.canonicalize().unwrap(),
        expected.canonicalize().unwrap()
    );
    assert!(resolved.is_dir());
    let persisted = store.task_for_dispatch("default", &task.id).unwrap();
    assert_eq!(
        persisted.workspace_path.as_deref(),
        Some(resolved.to_string_lossy().as_ref())
    );
    let adds = git.calls_with("add");
    assert_eq!(adds.len(), 1, "{adds:?}");
    assert!(adds[0].iter().any(|arg| arg == "-b"), "{adds:?}");
    assert!(adds[0].iter().any(|arg| arg == &format!("wt/{}", task.id)));

    // A second resolve reuses the existing linked worktree on the task's own branch.
    let again = store
        .resolve_task_workspace_with_git("default", &task.id, None, &git)
        .unwrap();
    assert_eq!(again, resolved);
    assert_eq!(git.calls_with("add").len(), 1);

    // An existing branch is reused without `-b`.
    config.lock().unwrap().branch_exists = true;
    let second = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(repo.display().to_string())),
        )
        .unwrap()
        .task;
    let resolved_second = store
        .resolve_task_workspace_with_git("default", &second.id, None, &git)
        .unwrap();
    assert!(resolved_second.is_dir());
    let adds = git.calls_with("add");
    assert_eq!(adds.len(), 2, "{adds:?}");
    assert!(!adds[1].iter().any(|arg| arg == "-b"), "{adds:?}");

    // No workspace_path is refused with the board default-workdir guidance.
    let missing = store
        .create_task("default", &op(), worktree_task(None))
        .unwrap()
        .task;
    let error = store
        .resolve_task_workspace_with_git("default", &missing.id, None, &git)
        .unwrap_err()
        .to_string();
    assert!(error.contains("default_workdir"), "{error}");

    // A path outside any git repo is refused instead of guessing a checkout.
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let bad = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(outside.display().to_string())),
        )
        .unwrap()
        .task;
    let error = store
        .resolve_task_workspace_with_git("default", &bad.id, None, &git)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not inside a git repo"), "{error}");

    // A failing git worktree add surfaces the action and branch in the error.
    config.lock().unwrap().fail_add = true;
    let failing = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(repo.display().to_string())),
        )
        .unwrap()
        .task;
    let error = store
        .resolve_task_workspace_with_git("default", &failing.id, None, &git)
        .unwrap_err()
        .to_string();
    assert!(error.contains("git worktree add failed"), "{error}");
    assert!(error.contains(&format!("wt/{}", failing.id)), "{error}");
}

#[test]
fn worktree_cleanup_preserves_dirty_or_unpushed_and_removes_clean_tree() {
    let (dir, store) = store();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let (git, config) = FakeGit::new(&repo);
    let task = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(repo.display().to_string())),
        )
        .unwrap()
        .task;
    let workspace = store
        .resolve_task_workspace_with_git("default", &task.id, None, &git)
        .unwrap();
    store
        .complete_task(
            "default",
            &op(),
            &task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();

    // Dirty tree is preserved and never handed to `git worktree remove`.
    config.lock().unwrap().dirty = true;
    assert!(
        !store
            .cleanup_workspace_after_terminal_with_git("default", &task.id, &git)
            .unwrap()
    );
    assert!(workspace.is_dir());
    assert!(git.calls_with("remove").is_empty());

    // Unpushed commits (no remote-tracking ref contains HEAD) are preserved too.
    config.lock().unwrap().dirty = false;
    config.lock().unwrap().reachable = false;
    assert!(
        !store
            .cleanup_workspace_after_terminal_with_git("default", &task.id, &git)
            .unwrap()
    );
    assert!(workspace.is_dir());
    assert!(git.calls_with("remove").is_empty());

    // Clean + reachable removes the worktree and deletes the auto-generated wt/<id> branch.
    config.lock().unwrap().reachable = true;
    assert!(
        store
            .cleanup_workspace_after_terminal_with_git("default", &task.id, &git)
            .unwrap()
    );
    assert!(!workspace.exists());
    let removes = git.calls_with("remove");
    assert_eq!(removes.len(), 1, "{removes:?}");
    let branch_deletes: Vec<Vec<String>> = git
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|args| args.iter().any(|arg| arg == "-D"))
        .cloned()
        .collect();
    assert_eq!(branch_deletes.len(), 1, "{branch_deletes:?}");
    assert!(
        branch_deletes[0]
            .iter()
            .any(|arg| arg == &format!("wt/{}", task.id))
    );
}

#[test]
fn worktree_cleanup_defers_when_shared_with_another_live_task() {
    let (dir, store) = store();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let (git, _config) = FakeGit::new(&repo);
    let task = store
        .create_task(
            "default",
            &op(),
            worktree_task(Some(repo.display().to_string())),
        )
        .unwrap()
        .task;
    let workspace = store
        .resolve_task_workspace_with_git("default", &task.id, None, &git)
        .unwrap();
    let shared = store
        .create_task(
            "default",
            &op(),
            NewTask {
                title: "sharing".to_owned(),
                assignee: "worker".to_owned(),
                workspace_kind: Some("worktree".to_owned()),
                workspace_path: Some(workspace.display().to_string()),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    // Mark only the first task done while the second is still live and shares the path.
    store
        .complete_task(
            "default",
            &op(),
            &task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert!(
        !store
            .cleanup_workspace_after_terminal_with_git("default", &task.id, &git)
            .unwrap()
    );
    assert!(workspace.is_dir());
    assert!(git.calls_with("remove").is_empty());
    let events = store.list_events("default", &task.id).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "workspace_cleanup_deferred_shared"),
        "{events:?}"
    );
    let _ = shared;
}
