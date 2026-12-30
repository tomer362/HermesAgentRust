use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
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

fn cli_in(state: &Path, directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();
    profile
}

fn trusted(profile: &Path) -> Vec<String> {
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    hermes_config::document::get_path(&config, "skills.trusted_project_dirs")
        .unwrap()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

fn project(temporary: &TempDir) -> PathBuf {
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join(".hermes/skills/demo")).unwrap();
    std::fs::write(project.join(".hermes/skills/demo/SKILL.md"), "# Demo\n").unwrap();
    // The command resolves symlinks (macOS temp dirs live behind /var -> /private/var).
    project.canonicalize().unwrap()
}

#[test]
fn trust_and_untrust_manage_the_config_list() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let project = project(&temporary);

    let output = cli(&state, &["skills", "trust", project.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains(&format!("Trusted: {}", project.display())),
        "{text}"
    );
    assert!(text.contains("1 project skill(s) will load"), "{text}");
    let stored = trusted(&profile);
    assert_eq!(stored.len(), 1);
    assert_eq!(Path::new(&stored[0]), project.as_path());
    // The trusted project skill now loads in `skills list` from inside the repo.
    let listed = cli_in(&state, &project, &["skills", "list", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(rows.iter().any(|row| row["name"] == "demo"), "{rows:?}");

    let again = cli(&state, &["skills", "trust", project.to_str().unwrap()]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("Already trusted"));
    assert_eq!(trusted(&profile).len(), 1);

    let untrust = cli(&state, &["skills", "untrust", project.to_str().unwrap()]);
    assert!(untrust.status.success(), "{}", stderr(&untrust));
    assert!(stdout(&untrust).contains(&format!("Untrusted: {}", project.display())));
    assert!(trusted(&profile).is_empty());
    let listed = cli_in(&state, &project, &["skills", "list", "--json"]);
    assert!(listed.status.success());
    let rows: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(rows.iter().all(|row| row["name"] != "demo"), "{rows:?}");

    let missing = cli(&state, &["skills", "untrust", project.to_str().unwrap()]);
    assert!(missing.status.success());
    assert!(stdout(&missing).contains("was not trusted"));
}

#[test]
fn trust_defaults_to_the_enclosing_git_checkout() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let project = project(&temporary);
    let nested = project.join("nested");
    std::fs::create_dir_all(&nested).unwrap();

    let output = cli_in(&state, &nested, &["skills", "trust"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains(&format!("Trusted: {}", project.display())));
    assert_eq!(Path::new(&trusted(&profile)[0]), project.as_path());

    let outside = temporary.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let missing = cli_in(&state, &outside, &["skills", "trust"]);
    assert!(missing.status.success());
    assert!(stdout(&missing).contains("Not inside a git checkout"));

    let not_dir = cli(&state, &["skills", "trust", "/definitely/not/a/path"]);
    assert!(not_dir.status.success());
    assert!(stdout(&not_dir).contains("Not a directory"));
}

#[test]
fn string_form_trusted_dirs_is_kept_as_one_entry() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let one = temp.path().join("one");
    let two = temp.path().join("two");
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    let quoted = serde_json::to_string(&one.to_string_lossy()).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!("model:\n  default: safe-model\nskills:\n  trusted_project_dirs: {quoted}\n"),
    )
    .unwrap();
    let output = cli(&state, &["skills", "trust", two.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    let dirs = config["skills"]["trusted_project_dirs"].as_array().unwrap();
    assert_eq!(dirs.len(), 2, "{dirs:?}");
    assert_eq!(dirs[0], one.display().to_string());
    let untrust = cli(&state, &["skills", "untrust", one.to_str().unwrap()]);
    assert!(untrust.status.success(), "{}", stderr(&untrust));
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        config["skills"]["trusted_project_dirs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn trust_skill_count_ignores_symlinked_project_skills_and_escape_roots() {
    use std::os::unix::fs::symlink;

    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let project = project(&temporary);
    let outside = temporary.path().join("outside");
    std::fs::create_dir_all(outside.join("escaped")).unwrap();
    std::fs::write(outside.join("escaped/SKILL.md"), "# Escaped\n").unwrap();
    symlink(&outside, project.join(".hermes/skills/escaped-link")).unwrap();
    // A symlinked root itself is not counted either.
    let other = temporary.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(project.join(".agents")).unwrap();
    symlink(&other, project.join(".agents/skills")).unwrap();

    let output = cli(&state, &["skills", "trust", project.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("1 project skill(s) will load"),
        "symlinked skills must not be counted: {text}"
    );
    let listed = cli_in(&state, &project, &["skills", "list", "--json"]);
    assert!(listed.status.success(), "{}", stderr(&listed));
    let rows: Vec<Value> = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(rows.iter().any(|row| row["name"] == "demo"), "{rows:?}");
    assert!(rows.iter().all(|row| row["name"] != "escaped"), "{rows:?}");
}
