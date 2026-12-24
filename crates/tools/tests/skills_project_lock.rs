#![forbid(unsafe_code)]
//! File-tool lock guards (`write_file`/`patch`) and terminal guard wiring for user-locked skills
//! and their lock record.

use std::path::PathBuf;

use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolPreparation};
use hermes_tools::workspace::Workspace;
use hermes_tools::{Tools, Toolset, skill_usage};
use serde_json::{Value, json};

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "c1".to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

fn locked_fixture() -> (tempfile::TempDir, PathBuf, Tools) {
    let temporary = tempfile::tempdir().unwrap();
    let project = temporary.path().join("project");
    let state = temporary.path().join("state");
    std::fs::create_dir_all(project.join("skills/demo")).unwrap();
    std::fs::write(
        project.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: demo\n---\nBody.\n",
    )
    .unwrap();
    std::fs::write(project.join("notes.txt"), "alpha\n").unwrap();
    let workspace = Workspace::open(&project, &state).unwrap();
    let profile = project.clone();
    assert!(skill_usage::set_locked(&profile, "demo", true));
    std::fs::write(profile.join("skills/.usage.json"), {
        let mut data: Value = serde_json::from_str(
            &std::fs::read_to_string(profile.join("skills/.usage.json")).unwrap(),
        )
        .unwrap();
        data["demo"]["locked"] = json!(true);
        serde_json::to_string_pretty(&data).unwrap()
    })
    .unwrap();
    let tools = Tools::new(
        false,
        &[Toolset::FILE, Toolset::TERMINAL],
        Some(workspace),
        &profile,
    );
    (temporary, profile, tools)
}

#[tokio::test]
async fn write_file_and_patch_refuse_locked_skill_paths_and_the_lock_record() {
    let (_temporary, profile, tools) = locked_fixture();
    let write_locked = call(
        "write_file",
        json!({"path": "skills/demo/SKILL.md", "content": "changed"}),
    );
    match tools.prepare(&write_locked).unwrap() {
        ToolPreparation::Blocked(reason) => assert!(reason.contains("locked"), "{reason}"),
        other => panic!(
            "expected blocked, got {}",
            matches!(other, ToolPreparation::Ready(_))
        ),
    }
    let invoked = tools.invoke(&write_locked, &[]).await.unwrap();
    let payload: Value = serde_json::from_str(&invoked).unwrap();
    assert!(
        payload["error"].as_str().unwrap().contains("locked"),
        "{payload}"
    );
    assert!(
        std::fs::read_to_string(profile.join("skills/demo/SKILL.md"))
            .unwrap()
            .contains("Body.")
    );

    let patch_locked = call(
        "patch",
        json!({"path": "skills/demo/SKILL.md", "old_string": "Body.", "new_string": "Changed."}),
    );
    match tools.prepare(&patch_locked).unwrap() {
        ToolPreparation::Blocked(reason) => assert!(reason.contains("locked"), "{reason}"),
        other => panic!(
            "unexpected write preparation: {}",
            matches!(other, ToolPreparation::Ready(_))
        ),
    }

    // V4A move target inside the locked skill is refused too.
    let v4a_move = call(
        "patch",
        json!({"patch": "*** Begin Patch\n*** Update File: notes.txt\n@@\n-alpha\n+beta\n*** Move File: notes.txt -> skills/demo/SKILL.md\n*** End Patch\n"}),
    );
    match tools.prepare(&v4a_move).unwrap() {
        ToolPreparation::Blocked(reason) => assert!(reason.contains("locked"), "{reason}"),
        other => panic!(
            "unexpected v4a preparation: {}",
            matches!(other, ToolPreparation::Ready(_))
        ),
    }

    // The lock record itself is protected.
    let record_write = call(
        "write_file",
        json!({"path": "skills/.usage.json", "content": "{}"}),
    );
    match tools.prepare(&record_write).unwrap() {
        ToolPreparation::Blocked(reason) => assert!(reason.contains("lock"), "{reason}"),
        other => panic!(
            "unexpected record preparation: {}",
            matches!(other, ToolPreparation::Ready(_))
        ),
    }

    // Free files still prepare normally.
    let free = call("write_file", json!({"path": "free.txt", "content": "ok\n"}));
    assert!(matches!(
        tools.prepare(&free).unwrap(),
        ToolPreparation::Ready(_)
    ));
}
