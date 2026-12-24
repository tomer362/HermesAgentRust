use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const SKILL: &str = "---\nname: demo\ndescription: Use when demoing. Shows things.\nversion: 1.0.0\nauthor: Hermes Agent\nlicense: MIT\nmetadata:\n  hermes:\n    tags: [demo]\n---\n# Demo\nStep one.\n";

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder"])
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn seed(state: &Path) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(profile.join("skills")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "curator:\n  enabled: true\n  stale_after_days: 14\n  archive_after_days: 30\n",
    )
    .unwrap();
    profile
}

fn write_skill(profile: &Path, rel: &str, name: &str) {
    let dir = profile.join("skills").join(rel);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Demo skill.\n---\n# {name}\nBody.\n"),
    )
    .unwrap();
}

#[test]
fn lock_unlock_and_status_round_trip() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "ops/deploy-runbook", "deploy-runbook");

    let locked = cli(&state, &["curator", "lock", "ops/deploy-runbook"]);
    assert!(
        locked.status.success(),
        "{}",
        String::from_utf8_lossy(&locked.stderr)
    );
    let text = stdout(&locked);
    assert!(text.contains("locked 'deploy-runbook'"), "{text}");
    assert!(
        text.contains("hermes curator unlock deploy-runbook"),
        "{text}"
    );
    let usage: Value =
        serde_json::from_str(&std::fs::read_to_string(profile.join("skills/.usage.json")).unwrap())
            .unwrap();
    assert_eq!(usage["deploy-runbook"]["locked"], true);
    assert_eq!(usage["deploy-runbook"]["pinned"], false);

    let status = cli(&state, &["curator", "status"]);
    assert!(status.status.success());
    let text = stdout(&status);
    assert!(text.contains("curator: ENABLED"), "{text}");
    assert!(text.contains("locked (1): deploy-runbook"), "{text}");

    let unlock = cli(&state, &["curator", "unlock", "deploy-runbook"]);
    assert!(unlock.status.success());
    assert!(stdout(&unlock).contains("unlocked 'deploy-runbook'"));
    let missing = cli(&state, &["curator", "lock", "no-such-skill"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stdout(&missing).contains("no skill named 'no-such-skill'"));
}

#[test]
fn pin_unpin_adopt_and_unmanaged_listing() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "legacy", "legacy");

    let status = cli(&state, &["curator", "status"]);
    assert!(stdout(&status).contains("no curator-managed skills"));
    assert!(stdout(&status).contains("unmanaged (no provenance marker): 1 total"));

    let listed = cli(&state, &["curator", "list-unmanaged"]);
    let text = stdout(&listed);
    assert!(text.contains("unmanaged skills (1):"), "{text}");
    assert!(text.contains("legacy"), "{text}");
    assert!(text.contains("no marker"), "{text}");

    let dry = cli(&state, &["curator", "adopt", "legacy", "--dry-run"]);
    assert!(stdout(&dry).contains("would adopt 1 skill(s)"));
    let adopted = cli(&state, &["curator", "adopt", "legacy"]);
    assert!(adopted.status.success());
    assert!(stdout(&adopted).contains("adopted 'legacy'"));
    let status = cli(&state, &["curator", "status"]);
    assert!(stdout(&status).contains("curator-managed skills: 1 total"));

    let pinned = cli(&state, &["curator", "pin", "legacy"]);
    assert!(pinned.status.success());
    assert!(stdout(&pinned).contains("pinned 'legacy' (will bypass auto-transitions)"));
    let status = cli(&state, &["curator", "status"]);
    assert!(stdout(&status).contains("pinned (1): legacy"));
    let unpinned = cli(&state, &["curator", "unpin", "legacy"]);
    assert!(unpinned.status.success());
    assert!(stdout(&unpinned).contains("unpinned 'legacy'"));
}

#[test]
fn archive_restore_prune_and_usage_report() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "demo", "demo");
    write_skill(&profile, "idle", "idle");
    let usage = json!({
        "demo": {"created_by": "agent", "state": "active", "use_count": 2, "view_count": 1,
                 "created_at": "2020-01-01T00:00:00+00:00", "pinned": false},
        "idle": {"created_by": "agent", "state": "active",
                 "created_at": "2020-01-01T00:00:00+00:00", "pinned": true}
    });
    std::fs::write(
        profile.join("skills/.usage.json"),
        serde_json::to_string_pretty(&usage).unwrap(),
    )
    .unwrap();

    let usage_out = cli(&state, &["curator", "usage", "--json"]);
    assert!(usage_out.status.success());
    let rows: Value = serde_json::from_slice(&usage_out.stdout).unwrap();
    let names: Vec<&str> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert!(
        names.contains(&"demo") && names.contains(&"idle"),
        "{names:?}"
    );

    let dry = cli(&state, &["curator", "prune", "--days", "30", "--dry-run"]);
    let text = stdout(&dry);
    assert!(text.contains("1 skill(s) idle >= 30d:"), "{text}");
    assert!(text.contains("demo"), "{text}");
    assert!(
        !text
            .lines()
            .any(|line| line.trim_start().starts_with("idle ")),
        "{text}"
    );
    assert!(!profile.join("skills/demo/.archive").exists());

    let pruned = cli(&state, &["curator", "prune", "--days", "30", "--yes"]);
    assert!(
        pruned.status.success(),
        "{}",
        String::from_utf8_lossy(&pruned.stderr)
    );
    assert!(profile.join("skills/.archive/demo/SKILL.md").is_file());
    assert!(!profile.join("skills/demo").exists());
    let archived = cli(&state, &["curator", "list-archived"]);
    assert_eq!(stdout(&archived).trim(), "demo");

    let restored = cli(&state, &["curator", "restore", "demo"]);
    assert!(restored.status.success());
    assert!(stdout(&restored).contains("restored to demo"));
    assert!(profile.join("skills/demo/SKILL.md").is_file());

    let archived = cli(&state, &["curator", "archive", "demo"]);
    assert!(archived.status.success());
    assert!(profile.join("skills/.archive/demo/SKILL.md").is_file());
}

#[test]
fn ledger_lists_entries_and_rolls_back_one_mutation() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let manage = hermes_tools::skill_manage::SkillManage::new(&profile);
    let created: Value = serde_json::from_str(&manage.invoke(
        &json!({"action": "create", "name": "demo", "content": SKILL}),
        false,
    ))
    .unwrap();
    assert_eq!(created["success"], true, "{created}");
    let patched: Value = serde_json::from_str(&manage.invoke(
        &json!({"action": "patch", "name": "demo", "old_string": "Step one.", "new_string": "Step two."}),
        false,
    ))
    .unwrap();
    assert_eq!(patched["success"], true, "{patched}");
    assert!(
        std::fs::read_to_string(profile.join("skills/demo/SKILL.md"))
            .unwrap()
            .contains("Step two.")
    );

    let listed = cli(&state, &["curator", "ledger", "--skill", "demo"]);
    let text = stdout(&listed);
    assert!(text.contains("patch"), "{text}");
    assert!(text.contains("create"), "{text}");
    let patch_entry = hermes_tools::skill_ledger::list_entries(&profile, Some("demo"), None)
        .into_iter()
        .find(|row| row["action"] == "patch")
        .unwrap();
    let id = patch_entry["id"].as_str().unwrap();

    let rolled = cli(&state, &["curator", "rollback", id, "--yes"]);
    assert!(
        rolled.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&rolled.stderr),
        String::from_utf8_lossy(&rolled.stdout)
    );
    assert!(stdout(&rolled).contains("rolled back entry"));
    let restored = std::fs::read_to_string(profile.join("skills/demo/SKILL.md")).unwrap();
    assert!(restored.contains("Step one."), "{restored}");
    assert!(!restored.contains("Step two."));

    let compact = cli(&state, &["curator", "ledger", "--compact"]);
    assert!(compact.status.success());
    assert!(stdout(&compact).contains("ledger compacted"));
    let missing = cli(&state, &["curator", "rollback", "nope", "--yes"]);
    assert_eq!(missing.status.code(), Some(1));
}

#[test]
fn pause_resume_and_unported_commands_report_clearly() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    let paused = cli(&state, &["curator", "pause"]);
    assert!(paused.status.success());
    assert!(stdout(&paused).contains("curator: paused"));
    let status = cli(&state, &["curator", "status"]);
    assert!(stdout(&status).contains("curator: PAUSED"));
    let resumed = cli(&state, &["curator", "resume"]);
    assert!(resumed.status.success());
    assert!(stdout(&resumed).contains("curator: resumed"));
    assert_eq!(cli(&state, &["curator", "run"]).status.code(), Some(1));
    assert!(stdout(&cli(&state, &["curator", "run"])).contains("not ported"));
    assert_eq!(cli(&state, &["curator", "backup"]).status.code(), Some(1));
    let _ = profile;
}
