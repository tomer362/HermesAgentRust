#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], envs: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[allow(dead_code)]
fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

#[test]
fn creates_lists_shows_and_deletes_bundles() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let empty = stdout(&cli(&state, &["bundles"], &[]));
    assert!(empty.contains("No bundles installed yet."), "{empty}");
    let expected_dir = profile.canonicalize().unwrap().join("skill-bundles");
    assert!(
        empty.contains(&expected_dir.display().to_string()),
        "{empty}"
    );

    let created = stdout(&cli(
        &state,
        &[
            "bundles",
            "create",
            "Clean Work",
            "--skill",
            "clean",
            "-s",
            "work",
            "-d",
            "Tidy the repo",
            "-i",
            "Use both skills.",
        ],
        &[],
    ));
    assert!(created.contains("Created bundle:"), "{created}");
    assert!(created.contains("Invoke with: /clean-work"), "{created}");
    let path = profile.join("skill-bundles/clean-work.yaml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("name: Clean Work"), "{text}");
    assert!(text.contains("- clean"), "{text}");
    assert!(text.contains("- work"), "{text}");
    assert!(text.contains("description: Tidy the repo"), "{text}");
    assert!(text.contains("instruction: Use both skills."), "{text}");

    let listed = stdout(&cli(&state, &["bundles", "list"], &[]));
    assert!(listed.contains("Skill Bundles (1)"), "{listed}");
    assert!(listed.contains("/clean-work"), "{listed}");
    assert!(listed.contains("Clean Work"), "{listed}");
    assert!(listed.contains("Tidy the repo"), "{listed}");

    let shown = stdout(&cli(&state, &["bundles", "show", "clean work"], &[]));
    assert!(shown.contains("/clean-work  Clean Work"), "{shown}");
    assert!(shown.contains("Skills (2):"), "{shown}");
    assert!(shown.contains("    - clean"), "{shown}");
    assert!(shown.contains("Instruction:"), "{shown}");

    let duplicate = cli(
        &state,
        &["bundles", "create", "clean work", "--skill", "clean"],
        &[],
    );
    assert!(!duplicate.status.success());
    assert!(
        stdout_text(&duplicate).contains("already exists"),
        "{}",
        stdout_text(&duplicate)
    );

    let forced = stdout(&cli(
        &state,
        &[
            "bundles",
            "create",
            "clean work",
            "--skill",
            "clean",
            "--force",
        ],
        &[],
    ));
    assert!(forced.contains("Created bundle:"), "{forced}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("Tidy the repo"), "{text}");

    let deleted = stdout(&cli(&state, &["bundles", "delete", "clean work"], &[]));
    assert!(deleted.contains("Deleted bundle:"), "{deleted}");
    assert!(!path.exists());
    let missing = cli(&state, &["bundles", "show", "clean work"], &[]);
    assert!(!missing.status.success());
    assert!(
        stdout_text(&missing).contains("not found"),
        "{}",
        stdout_text(&missing)
    );
}

#[test]
fn invalid_bundles_are_refused_and_duplicate_slugs_collapse() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);

    let cancelled = cli(&state, &["bundles", "create", "empty"], &[]);
    assert!(!cancelled.status.success());
    assert!(
        stdout_text(&cancelled).contains("Cancelled."),
        "{}",
        stdout_text(&cancelled)
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .args(["--state-dir"])
        .arg(&state)
        .args(["--profile", "coder", "bundles", "create", "empty"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"\n").unwrap();
    let no_skills = child.wait_with_output().unwrap();
    assert!(!no_skills.status.success());
    assert!(
        stdout_text(&no_skills).contains("A bundle must reference at least one skill."),
        "{}",
        stdout_text(&no_skills)
    );
    let bad_name = cli(&state, &["bundles", "create", "!!!", "-s", "clean"], &[]);
    assert!(!bad_name.status.success());
    assert!(
        stdout_text(&bad_name).contains("normalizes to an empty slug"),
        "{}",
        stdout_text(&bad_name)
    );

    let dir = profile.join("skill-bundles");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.yaml"), "name: Foo Bar\nskills:\n  - clean\n").unwrap();
    std::fs::write(dir.join("b.yaml"), "name: foo-bar\nskills:\n  - work\n").unwrap();
    std::fs::write(dir.join("broken.yaml"), "not: [a bundle]\n").unwrap();

    let listed = stdout(&cli(&state, &["bundles", "list"], &[]));
    assert!(listed.contains("Skill Bundles (1)"), "{listed}");
    assert!(listed.contains("Foo Bar"), "{listed}");
    assert!(!listed.contains("work"), "{listed}");

    let reloaded = stdout(&cli(&state, &["bundles", "reload"], &[]));
    assert!(
        reloaded.contains("No changes. 1 bundle(s) loaded."),
        "{reloaded}"
    );
}

#[test]
fn bundles_directory_env_override_is_honored() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let override_dir = temporary.path().join("bundles");
    std::fs::create_dir_all(&override_dir).unwrap();

    let created = stdout(&cli(
        &state,
        &["bundles", "create", "Remote", "--skill", "work"],
        &[("HERMES_BUNDLES_DIR", &override_dir)],
    ));
    assert!(created.contains("Created bundle:"), "{created}");
    assert!(override_dir.join("remote.yaml").is_file());
    assert!(
        !state
            .join("profiles/coder/skill-bundles/remote.yaml")
            .exists()
    );

    let listed = stdout(&cli(
        &state,
        &["bundles"],
        &[("HERMES_BUNDLES_DIR", &override_dir)],
    ));
    assert!(listed.contains("/remote"), "{listed}");
}
