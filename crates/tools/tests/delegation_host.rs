#![forbid(unsafe_code)]

use hermes_contracts::{SessionId, ToolCall};
use hermes_providers::{ApiMode, FixtureModel};
use hermes_runtime::ApprovalDecision;
use hermes_runtime::subagent::{ChildRequest, SubagentHost, SubagentRole};
use hermes_tools::Toolset;
use hermes_tools::delegation::{DelegationHost, DelegationHostOptions, child_toolsets};
use hermes_tools::workspace::Workspace;
use hermes_tools::write_file::ApprovalContext;
use serde_json::{Value, json};

fn request(subagent_id: &str, resume_session_id: Option<String>) -> ChildRequest {
    ChildRequest {
        task_index: 0,
        depth: 1,
        role: SubagentRole::Leaf,
        subagent_id: subagent_id.to_owned(),
        parent_session_id: Some("parent-session".to_owned()),
        parent_model: Some("parent-model".to_owned()),
        goal: "inspect child permissions".to_owned(),
        context: None,
        output_schema: None,
        images: Vec::new(),
        system_prompt: "You are a focused subagent working on a specific delegated task."
            .to_owned(),
        max_iterations: 4,
        resume_session_id,
    }
}

fn host(root: &std::path::Path, workspace: &std::path::Path, auto_approve: bool) -> DelegationHost {
    std::fs::create_dir_all(root).unwrap();
    std::fs::create_dir_all(workspace).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!(
            "model:\n  default: parent-model\ndelegation:\n  subagent_auto_approve: {auto_approve}\n"
        ),
    )
    .unwrap();
    let fixture_path = root.join("fixture.json");
    std::fs::write(
        &fixture_path,
        json!({
            "steps": [],
            "delegation": {"steps": [
                {"reply": {"type": "text", "chunks": ["child done"]}}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let fixture = FixtureModel::open(&fixture_path).unwrap();
    let _workspace = Workspace::open(workspace, root).unwrap();
    let toolsets = vec![
        Toolset::FILE,
        Toolset::TERMINAL,
        Toolset::DELEGATION,
        Toolset::PROJECT,
    ];
    let selected = child_toolsets(&toolsets, SubagentRole::Leaf);
    let options = DelegationHostOptions {
        profile: root.to_path_buf(),
        workspace_root: Some(workspace.to_path_buf()),
        workspace_state: root.to_path_buf(),
        toolsets: selected,
        mcp_tools: Vec::new(),
        depth: 0,
        parent_session_id: Some("parent-session".to_owned()),
        parent_model: "parent-model".to_owned(),
        parent_provider: Some("custom".to_owned()),
        parent_base_url: String::new(),
        parent_mode: ApiMode::ChatCompletions,
        parent_api_key: None,
        fixture: fixture.delegation_schedule(),
        compaction: None,
        approval_context: ApprovalContext::SingleQuery,
        process_registry: None,
        hooks: None,
    };
    DelegationHost::new(options)
}

async fn write_file_decision(child: &hermes_runtime::subagent::ChildAgent) -> ApprovalDecision {
    let call = ToolCall {
        id: "write-1".to_owned(),
        name: "write_file".to_owned(),
        arguments: json!({"path": "child.txt", "content": "hi"}),
    };
    child
        .tools
        .approve_external(child.session.id(), &call)
        .await
}

#[tokio::test]
async fn child_toolsets_block_project_and_restore_delegation_only_for_orchestrators() {
    let parent = [
        Toolset::PROJECT,
        Toolset::DELEGATION,
        Toolset::FILE,
        Toolset::MEMORY,
    ];
    assert_eq!(
        child_toolsets(&parent, SubagentRole::Leaf),
        vec![Toolset::FILE]
    );
    let orchestrator = child_toolsets(&parent, SubagentRole::Orchestrator);
    assert!(orchestrator.contains(&Toolset::FILE));
    assert!(orchestrator.contains(&Toolset::DELEGATION));
    assert!(!orchestrator.contains(&Toolset::PROJECT));
    assert!(!orchestrator.contains(&Toolset::MEMORY));
}

#[tokio::test]
async fn child_approval_inherits_context_and_honors_subagent_auto_approve() {
    let denied_dir = tempfile::tempdir().unwrap();
    let denied_host = host(
        &denied_dir.path().join("profile"),
        &denied_dir.path().join("workspace"),
        false,
    );
    let denied = denied_host.spawn(request("sa-0-deny", None)).await.unwrap();
    assert_eq!(
        write_file_decision(&denied).await,
        ApprovalDecision::Unavailable
    );

    let allowed_dir = tempfile::tempdir().unwrap();
    let allowed_host = host(
        &allowed_dir.path().join("profile"),
        &allowed_dir.path().join("workspace"),
        true,
    );
    let allowed = allowed_host
        .spawn(request("sa-0-allow", None))
        .await
        .unwrap();
    assert_eq!(
        write_file_decision(&allowed).await,
        ApprovalDecision::Approved
    );
}

#[tokio::test]
async fn spill_files_redact_secrets_and_resume_reopens_the_same_child_session() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let host = host(&profile, &dir.path().join("workspace"), true);
    let child = host.spawn(request("sa-0-resume", None)).await.unwrap();
    let child_session_id: SessionId = child.session.id().clone();
    drop(child);

    let spill = host
        .spill_summary(
            0,
            "Bearer abcdefghijklmnop and sk-proj-secretvalue1234567890",
        )
        .expect("spill path");
    let spilled = std::fs::read_to_string(&spill).unwrap();
    assert!(!spilled.contains("abcdefghijklmnop"));
    assert!(!spilled.contains("secretvalue1234567890"));

    let resumed = host
        .spawn(request("sa-0-resume", Some(child_session_id.to_string())))
        .await
        .unwrap();
    assert_eq!(resumed.session.id(), &child_session_id);
    let (parent, source): (Option<String>, Option<String>) =
        rusqlite::Connection::open(profile.join("sessions.sqlite3"))
            .unwrap()
            .query_row(
                "SELECT parent_session_id, source FROM session_metadata WHERE session_id = ?1",
                [child_session_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
    assert_eq!(parent.as_deref(), Some("parent-session"));
    assert_eq!(source.as_deref(), Some("subagent"));

    let mut redacted = json!({
        "results": [{
            "task_index": 0,
            "status": "completed",
            "model": "child-model",
            "summary": "token Bearer abcdefghijklmnop",
            "tool_trace": [{
                "tool": "web_extract",
                "input_summary": {
                    "argument_keys": ["url"],
                    "targets": {"url": "https://example.test/?token=sk-proj-secretvalue1234567890"}
                }
            }]
        }]
    });
    hermes_tools::redact::redact_sensitive_value(&mut redacted);
    let serialized = redacted.to_string();
    assert!(!serialized.contains("abcdefghijklmnop"));
    assert!(!serialized.contains("secretvalue1234567890"));
    assert_eq!(redacted["results"][0]["status"], json!("completed"));
    let _: Value = redacted;
}

#[tokio::test]
async fn worktree_isolation_creates_child_worktree_and_reports_finalize_payload() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "Hermes Tests"]);
    git(&["config", "user.email", "hermes@example.invalid"]);
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "initial"]);

    let profile = dir.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: parent-model\ndelegation:\n  worktree_isolation: true\n",
    )
    .unwrap();
    let fixture_path = profile.join("fixture.json");
    std::fs::write(
        &fixture_path,
        json!({
            "steps": [],
            "delegation": {"steps": [
                {"reply": {"type": "text", "chunks": ["child done"]}}
            ]}
        })
        .to_string(),
    )
    .unwrap();
    let fixture = FixtureModel::open(&fixture_path).unwrap();
    let host = DelegationHost::new(DelegationHostOptions {
        profile: profile.clone(),
        workspace_root: Some(repo.clone()),
        workspace_state: profile.clone(),
        toolsets: child_toolsets(&[Toolset::FILE, Toolset::DELEGATION], SubagentRole::Leaf),
        mcp_tools: Vec::new(),
        depth: 0,
        parent_session_id: Some("parent-session".to_owned()),
        parent_model: "parent-model".to_owned(),
        parent_provider: Some("custom".to_owned()),
        parent_base_url: String::new(),
        parent_mode: ApiMode::ChatCompletions,
        parent_api_key: None,
        fixture: fixture.delegation_schedule(),
        compaction: None,
        approval_context: ApprovalContext::SingleQuery,
        process_registry: None,
        hooks: None,
    });
    let child = host.spawn(request("sa-0-worktree", None)).await.unwrap();
    assert!(
        repo.join(".worktrees/subagent-sa-0-worktree").is_dir(),
        "worktree should be created before child runs"
    );
    assert!(
        std::fs::read_to_string(repo.join(".gitignore"))
            .unwrap_or_default()
            .contains(".worktrees/")
    );
    // On Windows an open workspace directory handle blocks `git worktree remove`, so drop the
    // child agent before collecting the finalize payload (matches the runtime result path).
    drop(child);
    let report = host.child_worktree_report("sa-0-worktree");
    assert_eq!(
        report["worktree"]["branch"],
        json!("hermes-subagent/subagent-sa-0-worktree")
    );
    assert_eq!(
        report["worktree"]["pruned"],
        json!(true),
        "unexpected worktree finalize report: {report}"
    );
    host.release_child_worktree("sa-0-worktree");
}
