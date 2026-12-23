use std::path::Path;
use std::process::{Command, Output};

use hermes_sqlite::{KanbanActor, KanbanStore, NewTask};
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
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "model:\n  default: fixture\n").unwrap();
    profile
}

fn true_program() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned())
    }
    #[cfg(not(windows))]
    {
        if Path::new("/usr/bin/true").exists() {
            "/usr/bin/true".to_owned()
        } else {
            "/bin/true".to_owned()
        }
    }
}

#[test]
fn kanban_tick_requires_explicit_opt_in() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["kanban", "tick", "--dry-run"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--enable-dispatcher-tick"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn kanban_tick_claims_and_spawns_worker_then_recovers_stale_with_fake_clock() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let store = KanbanStore::open_at(&profile.join("kanban.db")).unwrap();
    let operator = KanbanActor::operator("operator");
    let task = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "cli dispatch".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let state_arg = state.to_string_lossy().into_owned();
    let worker_program = true_program();
    let output = cli(
        &state,
        &[
            "kanban",
            "tick",
            "--enable-dispatcher-tick",
            "--now",
            "1000",
            "--claim-ttl-seconds",
            "10",
            "--worker-program",
            &worker_program,
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["spawned"].as_array().unwrap().len(), 1, "{report}");
    assert_eq!(report["spawned"][0][0], task.id);
    let running = store.task_for_dispatch("default", &task.id).unwrap();
    assert_eq!(running.status, "running");

    // Expired claim is reclaimed by a later fake-clock tick; with dry-run we only observe the reclaim.
    let output = cli(
        &state,
        &[
            "kanban",
            "tick",
            "--enable-dispatcher-tick",
            "--now",
            "1010",
            "--claim-ttl-seconds",
            "10",
            "--dry-run",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let report: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(report["reclaimed"][0], task.id, "{report}");
    assert_eq!(report["planned"][0][0], task.id, "{report}");

    // Bounded daemon with fake clock runs exactly max_iterations passes.
    let output = cli(
        &state,
        &[
            "kanban",
            "daemon",
            "--enable-dispatcher-daemon",
            "--now",
            "2000",
            "--interval-seconds",
            "10",
            "--max-iterations",
            "2",
            "--dry-run",
            "--json",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let reports: serde_json::Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(reports.as_array().unwrap().len(), 2, "{reports}");
    let _ = state_arg;
}

#[test]
fn kanban_daemon_requires_explicit_flag_and_bounded_iterations() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    seed(&state);
    let output = cli(&state, &["kanban", "daemon", "--max-iterations", "1"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("--enable-dispatcher-daemon"),
        "{}",
        stderr(&output)
    );
    let output = cli(
        &state,
        &[
            "kanban",
            "daemon",
            "--enable-dispatcher-daemon",
            "--max-iterations",
            "0",
        ],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("at least 1"),
        "{}",
        stderr(&output)
    );
}
