#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

fn cli(state: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("HERMES_NONINTERACTIVE");
    if cfg!(windows) {
        for var in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(var) {
                command.env(var, value);
            }
        }
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn import_agent_previews_applies_and_sync_refreshes_changed_sources() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let source = home.join(".claude");
    std::fs::create_dir_all(source.join("skills/demo")).unwrap();
    std::fs::write(source.join("CLAUDE.md"), "Always be kind.\n").unwrap();
    std::fs::write(source.join("skills/demo/SKILL.md"), "# demo v1\n").unwrap();
    let source_str = source.to_str().unwrap();

    let preview = cli(
        &state,
        &home,
        &[
            "import-agent",
            "claude-code",
            "--source",
            source_str,
            "--dry-run",
        ],
    );
    assert!(
        preview.status.success(),
        "{} {}",
        stdout(&preview),
        stderr(&preview)
    );
    let text = stdout(&preview);
    assert!(text.contains("Import preview (Claude Code)"), "{text}");
    assert!(text.contains("Dry run"), "{text}");
    assert!(!state.join("SOUL.md").exists());
    assert!(!state.join("import-sync.json").exists());

    let applied = cli(
        &state,
        &home,
        &["import-agent", "claude-code", "--source", source_str, "-y"],
    );
    assert!(
        applied.status.success(),
        "{} {}",
        stdout(&applied),
        stderr(&applied)
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(memory.contains("Always be kind."), "{memory}");
    assert_eq!(
        std::fs::read_to_string(state.join("skills/claude-code-imports/demo/SKILL.md")).unwrap(),
        "# demo v1\n"
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("import-sync.json")).unwrap())
            .unwrap();
    let first_digest = manifest["agents"]["claude-code"]["digest"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(first_digest.len(), 64);
    assert_eq!(
        manifest["agents"]["claude-code"]["imported_skills"],
        serde_json::json!(["demo"])
    );
    assert!(
        manifest["agents"]["claude-code"]["skill_digests"]["demo"]
            .as_str()
            .is_some_and(|digest| digest.len() == 64),
        "{manifest}"
    );

    // Unchanged sync is quiet and leaves the manifest timestamp/digest unchanged.
    let unchanged = cli(&state, &home, &["import-agent", "--sync"]);
    assert!(
        unchanged.status.success(),
        "{} {}",
        stdout(&unchanged),
        stderr(&unchanged)
    );
    let text = stdout(&unchanged);
    assert!(text.contains("Claude Code is up to date."), "{text}");
    assert!(text.contains("No agent sources changed."), "{text}");

    // Change both memory and skill; dry-run previews without writing.
    std::fs::write(source.join("CLAUDE.md"), "Always be kind.\n\nUse tabs.\n").unwrap();
    std::fs::write(source.join("skills/demo/SKILL.md"), "# demo v2\n").unwrap();
    let dry = cli(&state, &home, &["import-agent", "--sync", "--dry-run"]);
    assert!(dry.status.success(), "{} {}", stdout(&dry), stderr(&dry));
    let text = stdout(&dry);
    assert!(text.contains("Import preview (Claude Code)"), "{text}");
    assert!(text.contains("Sync would update Claude Code"), "{text}");
    assert!(
        !std::fs::read_to_string(state.join("memories/MEMORY.md"))
            .unwrap()
            .contains("Use tabs.")
    );
    assert_eq!(
        std::fs::read_to_string(state.join("skills/claude-code-imports/demo/SKILL.md")).unwrap(),
        "# demo v1\n"
    );

    let synced = cli(&state, &home, &["import-agent", "--sync"]);
    assert!(
        synced.status.success(),
        "{} {}",
        stdout(&synced),
        stderr(&synced)
    );
    assert!(
        stdout(&synced).contains("Synced Claude Code."),
        "{}",
        stdout(&synced)
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(memory.contains("Always be kind."), "{memory}");
    assert!(memory.contains("Use tabs."), "{memory}");
    assert_eq!(
        std::fs::read_to_string(state.join("skills/claude-code-imports/demo/SKILL.md")).unwrap(),
        "# demo v2\n"
    );
    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(state.join("import-sync.json")).unwrap())
            .unwrap();
    assert_ne!(
        manifest["agents"]["claude-code"]["digest"]
            .as_str()
            .unwrap(),
        first_digest
    );

    // A user-modified imported skill is not clobbered by sync.
    std::fs::write(
        state.join("skills/claude-code-imports/demo/SKILL.md"),
        "# user edit\n",
    )
    .unwrap();
    std::fs::write(source.join("skills/demo/SKILL.md"), "# demo v3\n").unwrap();
    let guarded = cli(&state, &home, &["import-agent", "--sync"]);
    assert!(
        guarded.status.success(),
        "{} {}",
        stdout(&guarded),
        stderr(&guarded)
    );
    assert!(
        stdout(&guarded).contains("skill 'demo' already exists"),
        "{}",
        stdout(&guarded)
    );
    assert_eq!(
        std::fs::read_to_string(state.join("skills/claude-code-imports/demo/SKILL.md")).unwrap(),
        "# user edit\n"
    );
}

#[test]
fn import_agent_sync_filter_and_missing_manifest() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let missing = cli(&state, &home, &["import-agent", "--sync"]);
    assert!(missing.status.success(), "{}", stderr(&missing));
    assert!(
        stdout(&missing).contains("No registered agent sync sources"),
        "{}",
        stdout(&missing)
    );

    let unknown = cli(&state, &home, &["import-agent", "claude-code", "--sync"]);
    assert!(unknown.status.success(), "{}", stderr(&unknown));
    assert!(stdout(&unknown).contains("No registered agent sync sources"));
}

#[test]
fn bare_import_agent_uses_a_single_detected_source_and_reports_none() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let none = cli(&state, &home, &["import-agent"]);
    assert!(!none.status.success());
    assert!(
        stdout(&none).contains("No other agent setup found on this computer"),
        "{}",
        stdout(&none)
    );
    assert!(stdout(&none).contains("hermes import-agent claude-code"));

    let source = home.join(".claude");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("CLAUDE.md"), "Detected instructions.\n").unwrap();
    let detected = cli(&state, &home, &["import-agent", "-y", "--from-setup"]);
    assert!(
        detected.status.success(),
        "{} {}",
        stdout(&detected),
        stderr(&detected)
    );
    let memory = std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap();
    assert!(memory.contains("Detected instructions."), "{memory}");
}
