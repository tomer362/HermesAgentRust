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

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    profile
}

#[test]
fn opt_out_writes_and_opt_in_removes_the_marker() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let marker = profile.join(".no-bundled-skills");

    let output = cli(&state, &["skills", "opt-out"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Opted out of bundled skills."), "{text}");
    assert!(
        text.contains("Existing skills on disk were left in place."),
        "{text}"
    );
    assert!(marker.is_file());
    assert!(
        std::fs::read_to_string(&marker)
            .unwrap()
            .contains("opted out of bundled-skill seeding")
    );

    let remove = cli(&state, &["skills", "opt-out", "--remove"]);
    assert!(remove.status.success());
    assert!(stdout(&remove).contains("Already opted out"));
    assert!(
        stdout(&remove).contains("No bundled skill source configured")
            || stdout(&remove).contains("No pristine bundled skills to remove")
    );

    let opt_in = cli(&state, &["skills", "opt-in"]);
    assert!(opt_in.status.success());
    assert!(stdout(&opt_in).contains("Opted back in."));
    assert!(!marker.exists());

    let again = cli(&state, &["skills", "opt-in"]);
    assert!(again.status.success());
    assert!(stdout(&again).contains("Not opted out"));

    let sync = cli(&state, &["skills", "opt-in", "--sync"]);
    assert!(sync.status.success());
    assert!(stdout(&sync).contains("No bundled skill source configured"));
}

#[test]
fn opt_out_remove_deletes_only_pristine_bundled_skills() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(&state);
    let bundled = TempDir::new().unwrap();
    for name in ["pristine", "edited"] {
        let dir = bundled.path().join("cat").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Bundled {name}.\n---\nStock.\n"),
        )
        .unwrap();
    }
    let bundled_str = bundled.path().to_str().unwrap();
    let sync = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args(["--profile", "coder", "skills", "opt-in", "--sync"])
        .env("HERMES_BUNDLED_SKILLS", bundled_str)
        .output()
        .unwrap();
    assert!(sync.status.success());
    assert!(stdout(&sync).contains("Synced bundled skills: 2 copied"));
    std::fs::write(
        profile.join("skills/cat/edited/SKILL.md"),
        "---\nname: edited\n---\nUser edit.\n",
    )
    .unwrap();
    let remove = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&state)
        .args([
            "--profile",
            "coder",
            "skills",
            "opt-out",
            "--remove",
            "--yes",
        ])
        .env("HERMES_BUNDLED_SKILLS", bundled_str)
        .output()
        .unwrap();
    assert!(
        remove.status.success(),
        "{}",
        String::from_utf8_lossy(&remove.stderr)
    );
    let text = stdout(&remove);
    assert!(text.contains("Removed: pristine"), "{text}");
    assert!(!profile.join("skills/cat/pristine").exists());
    assert!(profile.join("skills/cat/edited/SKILL.md").is_file());
    assert!(profile.join(".no-bundled-skills").is_file());
}
