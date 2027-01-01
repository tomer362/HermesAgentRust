#![forbid(unsafe_code)]

use hermes_contracts::{Message, SessionId, ToolCall};
use hermes_runtime::ToolDispatcher;
use hermes_tools::workspace::Workspace;
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};

async fn invoke(tools: &Tools, id: &str, name: &str, arguments: Value) -> Value {
    let call = ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    };
    let raw = tools.invoke(&call, &[] as &[Message]).await.unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

fn node_project(root: &std::path::Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"vitest","lint":"eslint .","dev":"vite"}}"#,
    )
    .unwrap();
    std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
}

#[tokio::test]
async fn successful_file_writes_mark_ledger_stale_and_drive_verify_on_stop_nudge() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let profile = dir.path().join("profile");
    let state = dir.path().join("state");
    node_project(&project);
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "agent:\n  verify_on_stop: true\n",
    )
    .unwrap();
    let workspace = Workspace::open(&project, &state).unwrap();
    let session = SessionId::try_from("sess-verify-tools".to_owned()).unwrap();
    let mut tools = Tools::new(false, &[Toolset::FILE], Some(workspace), &profile);
    tools.scope_process_registry(&session);
    tools.begin_turn();

    let written = invoke(
        &tools,
        "w1",
        "write_file",
        json!({"path": "src/app.ts", "content": "export const value = 1;\n"}),
    )
    .await;
    assert!(written.get("error").is_none(), "{written}");
    let resolved = written["resolved_path"].as_str().unwrap().to_owned();

    let status = hermes_sqlite::verification_evidence::verification_status(
        &profile,
        session.as_str(),
        &project,
    );
    assert_eq!(status.status, "unverified", "{status:?}");
    assert_eq!(status.changed_paths, vec![resolved.clone()]);

    let nudge = tools
        .verification_stop_nudge(session.as_str(), 0)
        .expect("stale edit trips verify-on-stop");
    assert!(nudge.contains("pnpm run test"), "{nudge}");
    assert!(nudge.contains("hermes verify --json"), "{nudge}");
    assert!(nudge.contains(&resolved), "{nudge}");
    assert!(tools.verification_stop_nudge(session.as_str(), 2).is_none());

    // Prose-only turn does not trip the guard.
    tools.begin_turn();
    let doc = invoke(
        &tools,
        "w2",
        "write_file",
        json!({"path": "README.md", "content": "# Docs\n"}),
    )
    .await;
    assert!(doc.get("error").is_none(), "{doc}");
    assert!(tools.verification_stop_nudge(session.as_str(), 0).is_none());

    // A successful patch also marks stale and accumulates the edited path for this turn.
    tools.begin_turn();
    let patched = invoke(
        &tools,
        "p1",
        "patch",
        json!({
            "path": "src/app.ts",
            "old_string": "value = 1",
            "new_string": "value = 2"
        }),
    )
    .await;
    assert_eq!(patched["success"], true, "{patched}");
    let patch_nudge = tools
        .verification_stop_nudge(session.as_str(), 0)
        .expect("patch edit trips verify-on-stop");
    assert!(patch_nudge.contains(&resolved), "{patch_nudge}");

    // A scored pipeline run of the canonical verifier clears the stale state and nudge.
    hermes_sqlite::verification_evidence::record_terminal_result(
        &profile,
        "pnpm test 2>&1 | tail -5",
        &project,
        session.as_str(),
        0,
        "ok",
        Some(&[0, 0]),
    )
    .unwrap();
    assert!(tools.verification_stop_nudge(session.as_str(), 0).is_none());
}

#[test]
fn profile_terminal_config_wires_kill_grace_and_oneshot_linger_into_process_registry() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  daemon_term_grace_seconds: 4.5\n  oneshot_completion_wait_seconds: 30\n",
    )
    .unwrap();
    let registry = hermes_tools::terminal::background::Registry::with_profile(&profile);
    assert_eq!(registry.kill_grace_seconds(), 4.5);
    assert_eq!(registry.oneshot_completion_wait_seconds(), 30.0);

    // Negative config values floor to zero (disable escalation / linger), matching upstream.
    std::fs::write(
        profile.join("config.yaml"),
        "terminal:\n  daemon_term_grace_seconds: -5\n  oneshot_completion_wait_seconds: -2\n",
    )
    .unwrap();
    let floored = hermes_tools::terminal::background::Registry::with_profile(&profile);
    assert_eq!(floored.kill_grace_seconds(), 0.0);
    assert_eq!(floored.oneshot_completion_wait_seconds(), 0.0);
}
