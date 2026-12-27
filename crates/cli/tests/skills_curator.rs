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
fn pause_resume_run_and_backup_commands_succeed() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "demo", "demo");
    let paused = cli(&state, &["curator", "pause"]);
    assert!(paused.status.success());
    assert!(stdout(&paused).contains("curator: paused"));
    let status = cli(&state, &["curator", "status"]);
    assert!(stdout(&status).contains("curator: PAUSED"));
    let resumed = cli(&state, &["curator", "resume"]);
    assert!(resumed.status.success());
    assert!(stdout(&resumed).contains("curator: resumed"));

    let run = cli(&state, &["curator", "run"]);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let run_text = stdout(&run);
    assert!(
        run_text.contains("curator: running review pass..."),
        "{run_text}"
    );
    assert!(
        run_text.contains("curator: report written to"),
        "{run_text}"
    );
    assert!(profile.join("logs/curator").is_dir());

    let backup = cli(&state, &["curator", "backup", "--reason", "manual"]);
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stderr)
    );
    assert!(stdout(&backup).contains("snapshot created at"));
    let listed = cli(&state, &["curator", "rollback", "--list"]);
    assert!(listed.status.success());
    assert!(stdout(&listed).contains("manual"));
}

#[test]
fn curator_run_snapshots_and_rollback_restores_tree() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "demo", "demo");
    write_skill(&profile, "keep", "keep");
    let usage = json!({
        "demo": {"created_by": "agent", "state": "active", "use_count": 1,
                 "last_used_at": "2020-01-01T00:00:00+00:00",
                 "created_at": "2020-01-01T00:00:00+00:00", "pinned": false},
        "keep": {"created_by": "agent", "state": "active", "use_count": 1,
                 "last_used_at": "2026-12-20T00:00:00+00:00", "pinned": true}
    });
    std::fs::write(
        profile.join("skills/.usage.json"),
        serde_json::to_string_pretty(&usage).unwrap(),
    )
    .unwrap();

    let dry = cli(&state, &["curator", "run", "--dry-run"]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_text = stdout(&dry);
    assert!(dry_text.contains("DRY-RUN"), "{dry_text}");
    assert!(profile.join("skills/demo/SKILL.md").is_file());
    let state_value: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("skills/.curator_state")).unwrap(),
    )
    .unwrap();
    assert_eq!(state_value["run_count"], 0);
    assert!(
        state_value["last_run_summary"]
            .as_str()
            .unwrap()
            .starts_with("dry-run auto:")
    );

    let real = cli(&state, &["curator", "run"]);
    assert!(
        real.status.success(),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    let real_text = stdout(&real);
    assert!(real_text.contains("archived=1"), "{real_text}");
    assert!(profile.join("skills/.archive/demo/SKILL.md").is_file());
    assert!(!profile.join("skills/demo").exists());
    assert!(profile.join("skills/keep/SKILL.md").is_file());
    let report_dir = {
        let state_value: Value = serde_json::from_str(
            &std::fs::read_to_string(profile.join("skills/.curator_state")).unwrap(),
        )
        .unwrap();
        state_value["last_report_path"].as_str().unwrap().to_owned()
    };
    let run_json: Value = serde_json::from_str(
        &std::fs::read_to_string(std::path::Path::new(&report_dir).join("run.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(run_json["auto_transitions"]["archived"], 1);
    assert_eq!(run_json["archived"], json!([]));
    let report_md =
        std::fs::read_to_string(std::path::Path::new(&report_dir).join("REPORT.md")).unwrap();
    assert!(report_md.contains("archived (no LLM, pure time-based staleness): 1"));

    let backup = cli(&state, &["curator", "backup", "--reason", "manual"]);
    assert!(backup.status.success());
    let backup_text = stdout(&backup);
    assert!(backup_text.contains("snapshot created at"), "{backup_text}");
    let backup_path = backup_text
        .split("snapshot created at ")
        .nth(1)
        .unwrap()
        .trim();
    let backup_id = std::path::Path::new(backup_path)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // Mutate the live tree, then roll back to the manual snapshot.
    std::fs::write(profile.join("skills/keep/SKILL.md"), "changed\n").unwrap();
    write_skill(&profile, "new-skill", "new");
    let rolled = cli(
        &state,
        &["curator", "rollback", "--id", &backup_id, "--yes"],
    );
    assert!(
        rolled.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&rolled.stderr),
        String::from_utf8_lossy(&rolled.stdout)
    );
    let rolled_text = stdout(&rolled);
    assert!(
        rolled_text.contains("restored from snapshot"),
        "{rolled_text}"
    );
    assert!(
        std::fs::read_to_string(profile.join("skills/keep/SKILL.md"))
            .unwrap()
            .contains("Body.")
    );
    assert!(!profile.join("skills/new-skill").exists());
    let backups = profile.join("skills/.curator_backups");
    assert!(std::fs::read_dir(&backups).unwrap().flatten().any(|entry| {
        std::fs::read_to_string(entry.path().join("manifest.json"))
            .map(|text| text.contains("pre-rollback"))
            .unwrap_or(false)
    }));
}

#[test]
fn curator_run_fires_post_curator_run_plugin_hook() {
    let temp = TempDir::new().unwrap();
    let state = temp.path().join("home");
    let profile = seed(&state);
    write_skill(&profile, "demo", "demo");
    std::fs::write(
        profile.join("config.yaml"),
        "curator:\n  enabled: true\nplugins:\n  isolation: host\n  enabled: [hookplugin]\n",
    )
    .unwrap();
    let plugin = profile.join("plugins/hookplugin");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        "name: hookplugin\nversion: 1.0.0\ndescription: hook fixture\n",
    )
    .unwrap();
    std::fs::write(
        plugin.join("__init__.py"),
        r#"
import json, os

def register(ctx):
    def on_curator(run_dir=None, run_json_path=None, report_md_path=None, dry_run=None):
        target = os.path.join(os.path.dirname(__file__), "hook_fired.json")
        with open(target, "w", encoding="utf-8") as handle:
            json.dump({"run_dir": run_dir, "run_json_path": run_json_path,
                       "report_md_path": report_md_path, "dry_run": dry_run}, handle)
        return None
    ctx.register_hook("post_curator_run", on_curator)
"#,
    )
    .unwrap();
    let run = cli(&state, &["curator", "run"]);
    assert!(
        run.status.success(),
        "stderr={} stdout={}",
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );
    let fired = std::fs::read_to_string(plugin.join("hook_fired.json"))
        .expect("post_curator_run plugin hook should have fired");
    let payload: Value = serde_json::from_str(&fired).unwrap();
    assert_eq!(payload["dry_run"], false);
    let run_json_path = payload["run_json_path"].as_str().unwrap();
    assert!(std::path::Path::new(run_json_path).is_file(), "{payload}");
    assert_eq!(
        payload["report_md_path"].as_str().unwrap(),
        std::path::Path::new(run_json_path)
            .with_file_name("REPORT.md")
            .display()
            .to_string()
    );
}
