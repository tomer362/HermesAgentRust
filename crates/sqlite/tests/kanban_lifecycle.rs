use std::fs;

use hermes_sqlite::{
    CompleteInput, KanbanActor, KanbanStore, NewNotifySub, NewTask, ReviewInput, TaskQuery,
    is_managed_scratch_path, managed_workspace_roots,
};

fn store() -> (tempfile::TempDir, KanbanStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    (dir, store)
}

fn operator() -> KanbanActor {
    KanbanActor::operator("operator")
}

fn new_task(title: &str, assignee: &str) -> NewTask {
    NewTask {
        title: title.to_owned(),
        assignee: assignee.to_owned(),
        ..NewTask::default()
    }
}

#[test]
fn notify_subscriptions_track_cursor_and_claim_events_atomically() {
    let (_dir, store) = store();
    let actor = operator();
    let task = store
        .create_task("default", &actor, new_task("notify me", "worker"))
        .unwrap()
        .task;
    let sub = store
        .add_notify_sub(&NewNotifySub {
            task_id: task.id.clone(),
            platform: "Telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-7".to_owned()),
            delivery_metadata: Some(serde_json::json!({"chat_type": "dm", "keep": 1})),
            ..NewNotifySub::default()
        })
        .unwrap();
    assert_eq!(sub.platform, "telegram");
    assert_eq!(sub.delivery_mode, "notify");
    assert_eq!(sub.delivery_metadata.as_ref().unwrap()["keep"], 1);
    // Re-subscribing merges metadata and takes last-write-wins delivery mode while
    // preserving the original owner profile.
    let sub = store
        .add_notify_sub(&NewNotifySub {
            task_id: task.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-7".to_owned()),
            notifier_profile: Some("owner-a".to_owned()),
            delivery_mode: Some("wake".to_owned()),
            delivery_metadata: Some(serde_json::json!({"extra": "yes"})),
            ..NewNotifySub::default()
        })
        .unwrap();
    assert_eq!(sub.delivery_mode, "wake");
    assert_eq!(sub.notifier_profile.as_deref(), Some("owner-a"));
    let meta = sub.delivery_metadata.as_ref().unwrap();
    assert_eq!(meta["keep"], 1);
    assert_eq!(meta["extra"], "yes");
    let again = store
        .add_notify_sub(&NewNotifySub {
            task_id: task.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-1".to_owned(),
            thread_id: Some("topic-7".to_owned()),
            notifier_profile: Some("owner-b".to_owned()),
            ..NewNotifySub::default()
        })
        .unwrap();
    assert_eq!(again.delivery_mode, "wake");
    assert_eq!(again.notifier_profile.as_deref(), Some("owner-a"));

    // A subscription added before completion starts caught up at the current event id
    // and then receives only newer terminal events.
    let done = store
        .complete_task(
            "default",
            &actor,
            &task.id,
            CompleteInput {
                summary: Some("finished".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(done.task.status, "done");
    let claim = store
        .claim_unseen_events_for_sub(
            &task.id,
            "telegram",
            "chat-1",
            Some("topic-7"),
            Some(&["completed", "blocked"]),
        )
        .unwrap();
    assert_eq!(claim.events.len(), 1);
    assert_eq!(claim.events[0].kind, "completed");
    assert!(claim.new_cursor > claim.old_cursor);
    // Cursor was advanced atomically: a second claim sees nothing.
    let second = store
        .claim_unseen_events_for_sub(
            &task.id,
            "telegram",
            "chat-1",
            Some("topic-7"),
            Some(&["completed", "blocked"]),
        )
        .unwrap();
    assert!(second.events.is_empty());
    // Rewind (CAS) restores the unclaimed event for replay.
    assert!(
        store
            .rewind_notify_cursor(
                &task.id,
                "telegram",
                "chat-1",
                Some("topic-7"),
                claim.new_cursor,
                claim.old_cursor,
            )
            .unwrap()
    );
    let (_, replayed) = store
        .unseen_events_for_sub(
            &task.id,
            "telegram",
            "chat-1",
            Some("topic-7"),
            Some(&["completed"]),
        )
        .unwrap();
    assert_eq!(replayed.len(), 1);

    // A late subscription does not replay history.
    let late_task = store
        .create_task("default", &actor, new_task("late", "worker"))
        .unwrap()
        .task;
    store
        .complete_task(
            "default",
            &actor,
            &late_task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    let late = store
        .add_notify_sub(&NewNotifySub {
            task_id: late_task.id.clone(),
            platform: "telegram".to_owned(),
            chat_id: "chat-2".to_owned(),
            ..NewNotifySub::default()
        })
        .unwrap();
    assert_eq!(
        late.last_event_id,
        late.last_ping_event_id.max(late.last_event_id)
    );
    let (_, late_events) = store
        .unseen_events_for_sub(
            &late_task.id,
            "telegram",
            "chat-2",
            None,
            Some(&["completed"]),
        )
        .unwrap();
    assert!(late_events.is_empty());

    // Purge stale done subscriptions only after the retention window.
    assert_eq!(store.purge_stale_done_notify_subs(30, 100).unwrap(), 0);
    let purged = store
        .purge_stale_done_notify_subs(30, 1_900_000_000)
        .unwrap();
    assert_eq!(purged, 2);
    assert!(store.list_notify_subs(None, None, true).unwrap().is_empty());
    assert!(
        !store
            .remove_notify_sub(&task.id, "telegram", "chat-1", Some("topic-7"))
            .unwrap()
    );
    assert!(
        store
            .notify_cursor(&task.id, "telegram", "chat-1", Some("topic-7"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn fake_clock_claim_scheduling_and_stale_recovery() {
    let (_dir, store) = store();
    let actor = operator();
    let low = store
        .create_task(
            "default",
            &actor,
            NewTask {
                priority: 1,
                ..new_task("low", "worker")
            },
        )
        .unwrap()
        .task;
    let high = store
        .create_task(
            "default",
            &actor,
            NewTask {
                priority: 9,
                ..new_task("high", "worker")
            },
        )
        .unwrap()
        .task;
    // claim_next picks priority DESC, created_at ASC at the supplied clock.
    let (claimed, run) = store
        .claim_next_task_at("default", "worker", "lock-a", Some(10), 100, true)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, high.id);
    assert_eq!(run.started_at, 100);
    assert_eq!(run.claim_expires, Some(110));
    assert_eq!(store.count_running_tasks("default").unwrap(), 1);

    // Not expired at 109, reclaimed exactly at expiry.
    assert!(
        store
            .recover_stale_claims_at("default", 109, 2)
            .unwrap()
            .is_empty()
    );
    let reclaimed = store.recover_stale_claims_at("default", 110, 2).unwrap();
    assert_eq!(reclaimed, vec![high.id.clone()]);
    let reset = store.task_for_dispatch("default", &high.id).unwrap();
    assert_eq!(reset.status, "ready");
    assert!(reset.claim_lock.is_none());
    assert!(reset.current_run_id.is_none());
    let events = store.list_events("default", &high.id).unwrap();
    assert!(events.iter().any(|event| event.kind == "reclaimed"));
    assert_eq!(
        store.list_runs("default", &high.id).unwrap()[0]
            .outcome
            .as_deref(),
        Some("reclaimed")
    );

    // Second expiry reaches failure_limit=2 and auto-blocks with gave_up.
    let (again, _) = store
        .claim_next_task_at("default", "worker", "lock-b", Some(10), 200, true)
        .unwrap()
        .unwrap();
    assert_eq!(again.id, high.id);
    let reclaimed = store.recover_stale_claims_at("default", 210, 2).unwrap();
    assert_eq!(reclaimed, vec![high.id.clone()]);
    let blocked = store.task_for_dispatch("default", &high.id).unwrap();
    assert_eq!(blocked.status, "blocked");
    assert!(
        store
            .list_events("default", &high.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "gave_up")
    );
    // Low-priority card still schedulable.
    let (claimed_low, _) = store
        .claim_next_task_at("default", "worker", "lock-c", Some(10), 300, true)
        .unwrap()
        .unwrap();
    assert_eq!(claimed_low.id, low.id);

    // Review-lane claims restore review on stale recover.
    let review_task = store
        .create_task("default", &actor, new_task("review", "reviewer"))
        .unwrap()
        .task;
    let first = store
        .claim_task_at("default", &review_task.id, "worker", "l1", Some(60), 400)
        .unwrap();
    let worker = KanbanActor::worker("worker", &review_task.id, Some(first.id), None);
    let reviewed = store
        .request_review(
            "default",
            &worker,
            &review_task.id,
            ReviewInput {
                summary: "ready".to_owned(),
                metadata: None,
                reviewer: Some("reviewer".to_owned()),
            },
            Some(first.id),
        )
        .unwrap();
    assert_eq!(reviewed.status, "review");
    let review_run = store
        .claim_task_at("default", &review_task.id, "reviewer", "l2", Some(60), 500)
        .unwrap();
    let recovered = store.recover_stale_claims_at("default", 560, 5).unwrap();
    assert!(recovered.contains(&review_task.id));
    assert_eq!(
        store
            .task_for_dispatch("default", &review_task.id)
            .unwrap()
            .status,
        "review"
    );
    assert!(review_run.id > 0);

    // Orphan reconciliation (running with broken claim bookkeeping).
    let orphan = store
        .create_task("default", &actor, new_task("orphan", "worker"))
        .unwrap()
        .task;
    let _ = store
        .claim_task_at("default", &orphan.id, "worker", "lock-o", Some(10), 600)
        .unwrap();
    let connection = rusqlite::Connection::open(store.path()).unwrap();
    connection
        .execute(
            "UPDATE tasks SET status = 'running', claim_lock = NULL, claim_expires = NULL \
             WHERE id = ?1",
            [&orphan.id],
        )
        .unwrap();
    drop(connection);
    assert_eq!(
        store.reconcile_orphaned_running_at("default", 700).unwrap(),
        vec![orphan.id.clone()]
    );
    assert_eq!(
        store
            .task_for_dispatch("default", &orphan.id)
            .unwrap()
            .status,
        "ready"
    );
    assert!(
        store
            .list_events("default", &orphan.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "reconciled")
    );
    // No-heartbeat stale detection.
    let stale_id = store
        .create_task("default", &actor, new_task("stale", "worker"))
        .unwrap()
        .task
        .id;
    store
        .claim_task_at("default", &stale_id, "worker", "lock-s", Some(4_000), 1000)
        .unwrap();
    assert!(
        store
            .detect_stale_running_at("default", 1100, 300)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.detect_stale_running_at("default", 1300, 300).unwrap(),
        vec![stale_id.clone()]
    );
    let stale_task = store.task_for_dispatch("default", &stale_id).unwrap();
    assert_eq!(stale_task.status, "ready");
    assert!(
        store
            .list_events("default", &stale_id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "stale")
    );
}

#[test]
fn scratch_artifacts_are_staged_before_cleanup_and_path_policy_holds() {
    let (dir, store) = store();
    let actor = operator();
    let roots = managed_workspace_roots(store.path(), "default");
    assert!(roots[0].starts_with(dir.path()));
    let task = store
        .create_task("default", &actor, new_task("artifact task", "worker"))
        .unwrap()
        .task;
    let workspace = store.resolve_task_workspace("default", &task.id).unwrap();
    assert!(workspace.starts_with(dir.path().join("kanban/workspaces")));
    assert!(is_managed_scratch_path(&workspace, &roots));
    assert!(!is_managed_scratch_path(&roots[0], &roots));
    let artifact = workspace.join("report.txt");
    fs::write(&artifact, b"evidence").unwrap();
    let outcome = store
        .complete_task(
            "default",
            &actor,
            &task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: Some(serde_json::json!({"artifacts": [artifact.to_string_lossy()]})),
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(outcome.attachments.len(), 1);
    let staged = std::path::PathBuf::from(&outcome.attachments[0].stored_path);
    assert_ne!(staged, artifact);
    let canonical_root = std::fs::canonicalize(dir.path()).unwrap();
    assert!(
        staged.starts_with(
            canonical_root
                .join("kanban/attachments/default")
                .join(&task.id)
        )
    );
    assert_eq!(fs::read(&staged).unwrap(), b"evidence");
    assert!(
        !workspace.exists(),
        "managed scratch workspace is removed on completion"
    );
    // Completed event payload carries promoted artifact paths for the notifier.
    let event = store
        .list_events("default", &task.id)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "completed")
        .unwrap();
    assert_eq!(
        event.payload.as_ref().unwrap()["artifacts"][0].as_str(),
        Some(staged.to_string_lossy().as_ref())
    );

    // Review handoff stages the artifact but keeps the workspace for the reviewer.
    let review_task = store
        .create_task("default", &actor, new_task("review artifact", "worker"))
        .unwrap()
        .task;
    let review_ws = store
        .resolve_task_workspace("default", &review_task.id)
        .unwrap();
    let evidence = review_ws.join("evidence.json");
    fs::write(&evidence, b"{\"ok\":true}").unwrap();
    let run = store
        .claim_task_at(
            "default",
            &review_task.id,
            "worker",
            "lock-r",
            Some(60),
            1000,
        )
        .unwrap();
    let worker = KanbanActor::worker("worker", &review_task.id, Some(run.id), None);
    let reviewed = store
        .request_review(
            "default",
            &worker,
            &review_task.id,
            ReviewInput {
                summary: "ready".to_owned(),
                metadata: Some(serde_json::json!({"artifacts": [evidence.to_string_lossy()]})),
                reviewer: Some("reviewer".to_owned()),
            },
            Some(run.id),
        )
        .unwrap();
    assert_eq!(reviewed.status, "review");
    assert!(review_ws.exists());
    let staged_review = store
        .list_attachments("default", &actor, &review_task.id)
        .unwrap();
    assert_eq!(staged_review.len(), 1);
    assert!(std::path::Path::new(&staged_review[0].stored_path).exists());
    let review_event = store
        .list_events("default", &review_task.id)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "review_requested")
        .unwrap();
    assert_eq!(
        review_event.payload.as_ref().unwrap()["artifacts"][0].as_str(),
        Some(staged_review[0].stored_path.as_str())
    );

    // A declared artifact outside managed scratch is preserved as its original path.
    let outside_task = store
        .create_task("default", &actor, new_task("outside artifact", "worker"))
        .unwrap()
        .task;
    let outside = dir.path().join("outside.txt");
    fs::write(&outside, b"outside").unwrap();
    let outcome = store
        .complete_task(
            "default",
            &actor,
            &outside_task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: Some(serde_json::json!({"artifacts": [outside.to_string_lossy()]})),
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(
        outcome.attachments[0].stored_path,
        std::fs::canonicalize(&outside).unwrap().to_string_lossy()
    );

    // Missing declared scratch artifact fails closed and leaves no staged copy.
    let missing_task = store
        .create_task("default", &actor, new_task("missing artifact", "worker"))
        .unwrap()
        .task;
    let missing_ws = store
        .resolve_task_workspace("default", &missing_task.id)
        .unwrap();
    let missing = missing_ws.join("nope.txt");
    assert!(
        store
            .complete_task(
                "default",
                &actor,
                &missing_task.id,
                CompleteInput {
                    summary: Some("done".to_owned()),
                    result: None,
                    metadata: Some(serde_json::json!({"artifacts": [missing.to_string_lossy()]})),
                    created_cards: Vec::new(),
                },
                None,
            )
            .is_err()
    );
    assert_eq!(
        store
            .task_for_dispatch("default", &missing_task.id)
            .unwrap()
            .status,
        "ready"
    );
    assert!(
        store
            .list_attachments("default", &actor, &missing_task.id)
            .unwrap()
            .is_empty()
    );

    // Shared scratch workspace cleanup is deferred with an event.
    let shared_path = dir.path().join("kanban/workspaces/shared-dir");
    fs::create_dir_all(&shared_path).unwrap();
    let mut shared_task = new_task("shared a", "worker");
    shared_task.workspace_path = Some(shared_path.to_string_lossy().into_owned());
    let first = store
        .create_task("default", &actor, shared_task)
        .unwrap()
        .task;
    let mut shared_task_b = new_task("shared b", "worker");
    shared_task_b.workspace_path = Some(shared_path.to_string_lossy().into_owned());
    let second = store
        .create_task("default", &actor, shared_task_b)
        .unwrap()
        .task;
    store
        .complete_task(
            "default",
            &actor,
            &first.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert!(shared_path.exists());
    assert!(
        store
            .list_events("default", &first.id)
            .unwrap()
            .iter()
            .any(|event| event.kind == "workspace_cleanup_deferred_shared")
    );
    // Completing the sharer releases cleanup.
    store
        .complete_task(
            "default",
            &actor,
            &second.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert!(!shared_path.exists());

    // Path policy rejects worktrees, relative paths and unknown kinds at resolution.
    let mut worktree = new_task("wt", "worker");
    worktree.workspace_kind = Some("worktree".to_owned());
    worktree.workspace_path = Some(dir.path().join("repo").to_string_lossy().into_owned());
    let wt = store.create_task("default", &actor, worktree).unwrap().task;
    assert!(store.resolve_task_workspace("default", &wt.id).is_err());
    let mut relative = new_task("relative", "worker");
    relative.workspace_path = Some("relative-dir".to_owned());
    let rel = store.create_task("default", &actor, relative).unwrap().task;
    assert!(store.resolve_task_workspace("default", &rel.id).is_err());
    let mut dir_task = new_task("dir", "worker");
    dir_task.workspace_kind = Some("dir".to_owned());
    let dir_missing = store.create_task("default", &actor, dir_task).unwrap().task;
    assert!(
        store
            .resolve_task_workspace("default", &dir_missing.id)
            .is_err()
    );
    let existing = dir.path().join("existing-dir");
    fs::create_dir_all(&existing).unwrap();
    let mut dir_task = new_task("dir ok", "worker");
    dir_task.workspace_kind = Some("dir".to_owned());
    dir_task.workspace_path = Some(existing.to_string_lossy().into_owned());
    let dir_ok = store.create_task("default", &actor, dir_task).unwrap().task;
    assert_eq!(
        store.resolve_task_workspace("default", &dir_ok.id).unwrap(),
        existing
    );
    let _ = TaskQuery::default();
}
