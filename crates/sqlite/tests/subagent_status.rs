#![forbid(unsafe_code)]

use std::str::FromStr;

use hermes_contracts::SessionId;
use hermes_runtime::subagent::{SubagentCompletionRecord, SubagentJournal, SubagentStatusRecord};
use hermes_sqlite::{
    SUBAGENT_COMPLETION_PREFIX, SUBAGENT_LINEAGE_STATUS_KEY, SUBAGENT_STATUS_PREFIX, SqliteSession,
    SqliteSubagentJournal, completion_key, list_subagent_completions, list_subagent_statuses,
    load_subagent_completion, load_subagent_status, save_subagent_completion, save_subagent_status,
    set_delegation_lineage, state_meta_get_sync, state_meta_list_prefix, state_meta_set_sync,
};

#[tokio::test]
async fn subagent_status_and_tail_reuse_state_meta_and_lineage_markers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let parent = "parent-session".to_owned();
    let child_id = SessionId::from_str("20260103_040506_ab12cd").unwrap();
    let _session = SqliteSession::open(root.clone(), child_id.clone(), false)
        .await
        .unwrap();
    set_delegation_lineage(
        root.clone(),
        child_id.clone(),
        &parent,
        "sa-0-status",
        Some("child-model"),
        Some("custom"),
    )
    .await
    .unwrap();

    let running = SubagentStatusRecord {
        subagent_id: "sa-0-status".to_owned(),
        delegation_id: "deleg_1".to_owned(),
        task_index: 0,
        parent_session_id: Some(parent.clone()),
        child_session_id: Some(child_id.to_string()),
        goal: "inspect parser".to_owned(),
        model: Some("child-model".to_owned()),
        depth: 1,
        status: "running".to_owned(),
        exit_reason: None,
        started_at: 100.0,
        updated_at: 100.0,
        completed_at: None,
        live_transcript: Some(
            root.join("cache/delegation/live/deleg_1/task-0.log")
                .to_string_lossy()
                .into_owned(),
        ),
        transcript_tail: Some("kickoff: inspect parser".to_owned()),
        summary: None,
        error: None,
        resume: None,
        missed_steer: None,
        root: None,
        resumable: false,
        auto_attempts: 0,
        first_stopped_at: None,
    };
    save_subagent_status(&root, &running).unwrap();
    let loaded = load_subagent_status(&root, "sa-0-status").unwrap().unwrap();
    assert_eq!(loaded.status, "running");
    assert_eq!(loaded.goal, "inspect parser");
    assert_eq!(
        loaded.transcript_tail.as_deref(),
        Some("kickoff: inspect parser")
    );

    let prefix_rows = state_meta_list_prefix(&root, SUBAGENT_STATUS_PREFIX).unwrap();
    assert_eq!(prefix_rows.len(), 1);
    assert_eq!(prefix_rows[0].0, "subagent.status.sa-0-status");
    assert!(
        state_meta_get_sync(&root, "subagent.status.sa-0-status")
            .unwrap()
            .unwrap()
            .contains("inspect parser")
    );

    // A malformed sibling row stays out of the roster without hiding valid records.
    state_meta_set_sync(&root, "subagent.status.broken", "{not json").unwrap();
    let journal = SqliteSubagentJournal::new(root.clone());
    let completed = SubagentStatusRecord {
        status: "completed".to_owned(),
        exit_reason: Some("completed".to_owned()),
        updated_at: 105.0,
        completed_at: Some(105.0),
        transcript_tail: Some("end status=completed".to_owned()),
        summary: Some("done".to_owned()),
        ..running.clone()
    };
    journal.record(&completed);
    let rows = list_subagent_statuses(&root).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].subagent_id, "sa-0-status");
    assert_eq!(rows[0].status, "completed");
    assert_eq!(
        rows[0].transcript_tail.as_deref(),
        Some("end status=completed")
    );
    assert_eq!(rows[0].parent_session_id.as_deref(), Some(parent.as_str()));
    assert_eq!(
        journal.load("sa-0-status").unwrap().status,
        "completed",
        "journal load reads the newest durable row"
    );
    assert_eq!(journal.list().len(), 1);
    assert!(journal.load("missing").is_none());

    // Lineage markers stamped at spawn survive, with `_delegate_status` mirrored.
    let database = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let model_config: String = database
        .query_row(
            "SELECT model_config FROM session_metadata WHERE session_id = ?1",
            [child_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let model_config: serde_json::Value = serde_json::from_str(&model_config).unwrap();
    assert_eq!(model_config["_delegate_from"], serde_json::json!(parent));
    assert_eq!(
        model_config["_subagent_id"],
        serde_json::json!("sa-0-status")
    );
    assert_eq!(
        model_config[SUBAGENT_LINEAGE_STATUS_KEY],
        serde_json::json!("completed")
    );
}

#[test]
fn durable_completion_rows_round_trip_and_tolerate_malformed_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let mut record = SubagentCompletionRecord::pending(
        "deleg_abc",
        serde_json::json!({
            "type": "async_delegation",
            "delegation_id": "deleg_abc",
            "status": "completed",
            "summary": "done"
        }),
        100.0,
    );
    save_subagent_completion(&root, &record).unwrap();
    let loaded = load_subagent_completion(&root, "deleg_abc")
        .unwrap()
        .unwrap();
    assert_eq!(loaded.delegation_id, "deleg_abc");
    assert_eq!(loaded.delivery_state, "pending");
    assert_eq!(loaded.event["summary"], serde_json::json!("done"));

    assert!(record.claim("claim-1", 101.0));
    let journal = SqliteSubagentJournal::new(root.clone());
    journal.record_completion(&record);
    let mut loaded = journal.load_completion("deleg_abc").unwrap();
    assert_eq!(loaded.claim_id.as_deref(), Some("claim-1"));
    assert_eq!(loaded.delivery_attempts, 1);
    assert!(loaded.acknowledge("claim-1", 102.0));
    journal.record_completion(&loaded);
    assert_eq!(
        journal.load_completion("deleg_abc").unwrap().delivery_state,
        "delivered"
    );

    // Malformed sibling rows never hide valid records from restart replay.
    state_meta_set_sync(&root, &completion_key("broken"), "{not json").unwrap();
    let rows = list_subagent_completions(&root).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].delegation_id, "deleg_abc");
    assert_eq!(journal.list_completions().len(), 1);
    assert!(
        state_meta_list_prefix(&root, SUBAGENT_COMPLETION_PREFIX)
            .unwrap()
            .iter()
            .any(|(key, _)| key == "subagent.completion.deleg_abc")
    );
}
