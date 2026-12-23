use hermes_sqlite::{
    BLOCK_RECURRENCE_LIMIT, CompleteInput, KanbanActor, KanbanError, KanbanStore, NewTask,
    ReviewInput, TaskQuery,
};

fn store() -> (tempfile::TempDir, KanbanStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    (dir, store)
}

fn operator() -> KanbanActor {
    KanbanActor::operator("orchestrator")
}

fn task(title: &str, assignee: &str) -> NewTask {
    NewTask {
        title: title.to_owned(),
        assignee: assignee.to_owned(),
        ..NewTask::default()
    }
}

#[test]
fn creation_validates_and_is_idempotent_and_parent_gated() {
    let (dir, store) = store();
    let actor = operator();
    assert!(
        store
            .create_task("default", &actor, task(" ", "a"))
            .is_err()
    );
    assert!(
        store
            .create_task("default", &actor, task("x", " "))
            .is_err()
    );
    let mut relative = task("x", "a");
    relative.workspace_kind = Some("dir".to_owned());
    relative.workspace_path = Some("relative".to_owned());
    assert!(store.create_task("default", &actor, relative).is_err());
    assert!(
        store
            .create_task("bad board!", &actor, task("x", "a"))
            .is_err()
    );

    let parent = store
        .create_task("default", &actor, task("parent", "a"))
        .unwrap();
    assert_eq!(parent.task.status, "ready");
    let mut child = task("child", "b");
    child.parents = vec![parent.task.id.clone()];
    child.priority = 5;
    child.skills = vec!["review".to_owned()];
    child.skills.push("testing".to_owned());
    child.completion_contract = Some("local-only".to_owned());
    child.project_id = Some("proj".to_owned());
    child.max_runtime_seconds = Some(120);
    let child = store.create_task("default", &actor, child).unwrap();
    assert_eq!(child.task.status, "todo");
    assert_eq!(child.gated_by.as_deref(), Some(parent.task.id.as_str()));
    assert_eq!(child.task.project_id.as_deref(), Some("proj"));
    assert_eq!(child.task.max_runtime_seconds, Some(120));
    assert_eq!(child.task.priority, 5);
    assert_eq!(child.task.skills, ["review", "testing"]);

    let mut repeat = task("child", "b");
    repeat.idempotency_key = Some("k".to_owned());
    let first = store.create_task("default", &actor, repeat).unwrap();
    let mut repeat = task("ignored", "b");
    repeat.idempotency_key = Some("k".to_owned());
    let second = store.create_task("default", &actor, repeat).unwrap();
    assert!(first.created);
    assert!(!second.created);
    assert_eq!(first.task.id, second.task.id);

    let mut missing_parent = task("bad", "a");
    missing_parent.parents = vec!["t_missing".to_owned()];
    assert!(matches!(
        store.create_task("default", &actor, missing_parent),
        Err(KanbanError::Invalid(_))
    ));

    let claimed_early = store.claim_task("default", &child.task.id, "b", "lock", None);
    assert!(
        claimed_early.is_err(),
        "child cannot be claimed with undone parent"
    );
    let got = store.get_task("default", &actor, &child.task.id).unwrap();
    assert_eq!(got.status, "todo");
    assert_eq!(store.recompute_ready("default").unwrap(), 0);

    let outcome = store
        .complete_task(
            "default",
            &actor,
            &parent.task.id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(outcome.task.status, "done");
    let promoted = store.get_task("default", &actor, &child.task.id).unwrap();
    assert_eq!(promoted.status, "ready");
    assert!(
        store
            .list_events("default", &child.task.id)
            .unwrap()
            .iter()
            .any(|e| e.kind == "promoted")
    );
    // Reopen? completed parent blocks creation of new child until terminal is okay.
    let _ = dir;
}

#[test]
fn worker_scope_run_identity_and_delegated_child_fence() {
    let (_dir, store) = store();
    let actor = operator();
    let one = store
        .create_task("default", &actor, task("one", "worker"))
        .unwrap()
        .task;
    let two = store
        .create_task("default", &actor, task("two", "worker"))
        .unwrap()
        .task;
    let run = store
        .claim_task("default", &one.id, "worker", "claim-1", Some(60))
        .unwrap();
    let worker = KanbanActor::worker("worker", &one.id, Some(run.id), None);
    assert!(
        store
            .heartbeat("default", &worker, &one.id, Some("working"), Some(run.id))
            .is_ok()
    );
    assert!(
        store
            .heartbeat("default", &worker, &two.id, None, Some(run.id))
            .is_err()
    );
    assert!(
        store
            .complete_task(
                "default",
                &worker,
                &two.id,
                CompleteInput {
                    summary: Some("bad".to_owned()),
                    result: None,
                    metadata: None,
                    created_cards: Vec::new(),
                },
                Some(run.id),
            )
            .is_err()
    );
    let wrong_run = KanbanActor::worker("worker", &one.id, Some(run.id + 100), None);
    assert!(
        store
            .complete_task(
                "default",
                &wrong_run,
                &one.id,
                CompleteInput {
                    summary: Some("bad".to_owned()),
                    result: None,
                    metadata: None,
                    created_cards: Vec::new(),
                },
                Some(run.id),
            )
            .is_err()
    );
    let unbound = KanbanActor::worker("worker", &one.id, None, None);
    assert!(
        store
            .complete_task(
                "default",
                &unbound,
                &one.id,
                CompleteInput {
                    summary: Some("no".to_owned()),
                    result: None,
                    metadata: None,
                    created_cards: Vec::new(),
                },
                None,
            )
            .is_err()
    );
    // An operator cannot close a live worker's claim without run ownership proof.
    assert!(
        store
            .complete_task(
                "default",
                &actor,
                &one.id,
                CompleteInput {
                    summary: Some("operator".to_owned()),
                    result: None,
                    metadata: None,
                    created_cards: Vec::new(),
                },
                None,
            )
            .is_err()
    );
    let done = store
        .complete_task(
            "default",
            &worker,
            &one.id,
            CompleteInput {
                summary: Some("finished".to_owned()),
                result: None,
                metadata: None,
                created_cards: Vec::new(),
            },
            Some(run.id),
        )
        .unwrap();
    assert_eq!(done.task.status, "done");
    assert_eq!(done.attachments.len(), 0);
    assert_eq!(
        store.list_runs("default", &one.id).unwrap()[0]
            .outcome
            .as_deref(),
        Some("completed")
    );

    // Delegate children cannot mutate, even with a worker context.
    let child = KanbanActor {
        delegated_child: true,
        ..KanbanActor::worker("worker", &two.id, None, None)
    };
    assert!(matches!(
        store.create_task("default", &child, task("nope", "worker")),
        Err(KanbanError::Forbidden(_))
    ));
    assert!(matches!(
        store.add_comment("default", &child, &two.id, "nope"),
        Err(KanbanError::Forbidden(_))
    ));
    assert!(matches!(
        store.heartbeat("default", &child, &two.id, None, None),
        Err(KanbanError::Forbidden(_))
    ));
}

#[test]
fn complete_requires_evidence_and_checks_created_cards_and_artifacts() {
    let (dir, store) = store();
    let actor = operator();
    let task_id = store
        .create_task("default", &actor, task("work", "a"))
        .unwrap()
        .task
        .id;
    assert!(
        store
            .complete_task(
                "default",
                &actor,
                &task_id,
                CompleteInput {
                    summary: None,
                    result: None,
                    metadata: None,
                    created_cards: Vec::new(),
                },
                None,
            )
            .is_err()
    );
    assert!(
        store
            .complete_task(
                "default",
                &actor,
                &task_id,
                CompleteInput {
                    summary: Some("done".to_owned()),
                    result: None,
                    metadata: None,
                    created_cards: vec!["t_phantom".to_owned()],
                },
                None,
            )
            .is_err()
    );
    let events = store.list_events("default", &task_id).unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "completion_blocked_hallucination")
    );
    let artifact = dir.path().join("report.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let mut metadata = serde_json::json!({"artifacts": [artifact.to_string_lossy()]});
    assert!(
        store
            .complete_task(
                "default",
                &actor,
                &task_id,
                CompleteInput {
                    summary: Some("done".to_owned()),
                    result: None,
                    metadata: Some(serde_json::json!({"artifacts": ["relative.txt"]})),
                    created_cards: Vec::new(),
                },
                None,
            )
            .is_err()
    );
    let outcome = store
        .complete_task(
            "default",
            &actor,
            &task_id,
            CompleteInput {
                summary: Some("done".to_owned()),
                result: None,
                metadata: Some(metadata.take()),
                created_cards: Vec::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(outcome.attachments.len(), 1);
    assert_eq!(outcome.attachments[0].filename, "report.txt");
}

#[test]
fn block_routes_kinds_and_escalates_repeated_blocks() {
    let (_dir, store) = store();
    let actor = operator();
    let make = |title: &str| {
        store
            .create_task("default", &actor, task(title, "a"))
            .unwrap()
            .task
            .id
    };
    // dependency with no open parent is re-kinded to needs_input
    let no_parent = make("no-parent");
    let blocked = store
        .block_task(
            "default",
            &actor,
            &no_parent,
            Some("waiting"),
            Some("dependency"),
            None,
        )
        .unwrap();
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.block_kind.as_deref(), Some("needs_input"));
    let events = store.list_events("default", &no_parent).unwrap();
    assert!(events.iter().any(|event| event.kind == "blocked"));

    // A running task that acquires an open parent blocks as dependency -> todo.
    let child = make("child");
    let run = store
        .claim_task("default", &child, "a", "lock", Some(60))
        .unwrap();
    let parent = make("parent");
    let owner = KanbanActor::worker("a", &child, Some(run.id), None);
    store
        .link_tasks("default", &owner, &parent, &child)
        .unwrap();
    let waiting = store
        .block_task(
            "default",
            &owner,
            &child,
            Some("parent"),
            Some("dependency"),
            Some(run.id),
        )
        .unwrap();
    assert_eq!(waiting.status, "todo");
    assert_eq!(waiting.block_kind.as_deref(), Some("dependency"));
    assert!(
        store
            .list_events("default", &child)
            .unwrap()
            .iter()
            .any(|event| event.kind == "dependency_wait")
    );

    // Repeated stale blocks escalate to triage at the recurrence limit.
    let looped = make("loop");
    for round in 0..BLOCK_RECURRENCE_LIMIT {
        let current = store.get_task("default", &actor, &looped).unwrap();
        if current.status == "blocked" {
            let unblocked = store.unblock_task("default", &actor, &looped).unwrap();
            assert_eq!(unblocked.status, "ready");
        }
        let after = store
            .block_task(
                "default",
                &actor,
                &looped,
                Some("stuck"),
                Some("transient"),
                None,
            )
            .unwrap();
        if round + 1 == BLOCK_RECURRENCE_LIMIT {
            assert_eq!(after.status, "triage");
            assert_eq!(after.block_recurrences, BLOCK_RECURRENCE_LIMIT);
        } else {
            assert_eq!(after.status, "blocked");
        }
    }
    assert!(
        store
            .list_events("default", &looped)
            .unwrap()
            .iter()
            .any(|event| event.kind == "block_loop_detected")
    );

    // schedule/unblock and invalid kinds
    let scheduled_id = make("scheduled");
    assert!(
        store
            .block_task(
                "default",
                &actor,
                &scheduled_id,
                Some("x"),
                Some("bogus"),
                None
            )
            .is_err()
    );
    let scheduled = store
        .schedule_task("default", &actor, &scheduled_id, Some("later"), None)
        .unwrap();
    assert_eq!(scheduled.status, "scheduled");
    let unblocked = store
        .unblock_task("default", &actor, &scheduled_id)
        .unwrap();
    assert_eq!(unblocked.status, "ready");
    assert!(
        store
            .unblock_task("default", &actor, &scheduled_id)
            .is_err()
    );
}

#[test]
fn review_claim_changes_and_re_review_provenance() {
    let (_dir, store) = store();
    let actor = operator();
    let id = store
        .create_task("default", &actor, task("review me", "worker"))
        .unwrap()
        .task
        .id;
    let run = store
        .claim_task("default", &id, "worker", "lock", Some(60))
        .unwrap();
    let worker = KanbanActor::worker("worker", &id, Some(run.id), None);
    let reviewed = store
        .request_review(
            "default",
            &worker,
            &id,
            ReviewInput {
                summary: "ready for review".to_owned(),
                metadata: None,
                reviewer: Some("reviewer".to_owned()),
            },
            Some(run.id),
        )
        .unwrap();
    assert_eq!(reviewed.status, "review");
    assert_eq!(reviewed.assignee, "reviewer");
    assert!(
        store
            .request_changes("default", &actor, &id, "nope", None)
            .is_err()
    );
    let review_run = store
        .claim_task("default", &id, "reviewer", "review-lock", Some(60))
        .unwrap();
    let reviewer = KanbanActor::worker("reviewer", &id, Some(review_run.id), None);
    let changes = store
        .request_changes("default", &reviewer, &id, "fix tests", Some(review_run.id))
        .unwrap();
    assert_eq!(changes.task.status, "ready");
    assert_eq!(changes.task.assignee, "worker");
    assert_eq!(changes.implementer, "worker");

    // Re-review without an explicit reviewer restores the recorded reviewer.
    let run2 = store
        .claim_task("default", &id, "worker", "lock2", Some(60))
        .unwrap();
    let worker2 = KanbanActor::worker("worker", &id, Some(run2.id), None);
    let re_reviewed = store
        .request_review(
            "default",
            &worker2,
            &id,
            ReviewInput {
                summary: "second attempt".to_owned(),
                metadata: None,
                reviewer: None,
            },
            Some(run2.id),
        )
        .unwrap();
    assert_eq!(re_reviewed.status, "review");
    assert_eq!(re_reviewed.assignee, "reviewer");

    // Blocking a run that was claimed from review and unblocking restores review.
    let review_run2 = store
        .claim_task("default", &id, "reviewer", "review-lock-2", Some(60))
        .unwrap();
    let reviewer2 = KanbanActor::worker("reviewer", &id, Some(review_run2.id), None);
    let blocked = store
        .block_task(
            "default",
            &reviewer2,
            &id,
            Some("wait"),
            Some("needs_input"),
            Some(review_run2.id),
        )
        .unwrap();
    assert_eq!(blocked.status, "blocked");
    assert!(store.get_task("default", &actor, &id).unwrap().status == "blocked");
    let resumed = store.unblock_task("default", &actor, &id).unwrap();
    assert_eq!(resumed.status, "review");
}

#[test]
fn links_validate_cycles_self_and_gate_children() {
    let (_dir, store) = store();
    let actor = operator();
    let a = store
        .create_task("default", &actor, task("a", "w"))
        .unwrap()
        .task
        .id;
    let b = store
        .create_task("default", &actor, task("b", "w"))
        .unwrap()
        .task
        .id;
    let c = store
        .create_task("default", &actor, task("c", "w"))
        .unwrap()
        .task
        .id;
    assert!(store.link_tasks("default", &actor, &a, &a).is_err());
    assert!(
        store
            .link_tasks("default", &actor, "t_missing", &b)
            .is_err()
    );
    assert!(store.link_tasks("default", &actor, &a, &b).is_ok());
    // b is now todo behind a; link c -> a would cycle a->b and c->a? Actually c->a + a->b not cycle;
    // linking b -> a closes a->b->a.
    assert!(store.link_tasks("default", &actor, &b, &a).is_err());
    let linked = store.link_tasks("default", &actor, &c, &b);
    assert!(linked.is_ok());
    let b_task = store.get_task("default", &actor, &b).unwrap();
    assert_eq!(b_task.status, "todo");
    let mut expected_parents = vec![a.clone(), c.clone()];
    expected_parents.sort();
    assert_eq!(store.parent_ids("default", &b).unwrap(), expected_parents);
    assert_eq!(store.child_ids("default", &a).unwrap(), vec![b.clone()]);
    assert_eq!(store.unsatisfied_parents("default", &b).unwrap().len(), 2);

    // A running child cannot be linked unless its own worker proves run ownership.
    let d = store
        .create_task("default", &actor, task("d", "w"))
        .unwrap()
        .task
        .id;
    let run = store
        .claim_task("default", &d, "w", "lock", Some(60))
        .unwrap();
    assert!(store.link_tasks("default", &actor, &a, &d).is_err());
    let owner = KanbanActor::worker("w", &d, Some(run.id), None);
    assert!(store.link_tasks("default", &owner, &a, &d).is_ok());
}

#[test]
fn comments_tenant_scope_and_attachments_are_bounded() {
    let (dir, store) = store();
    let actor = operator();
    let id = store
        .create_task("default", &actor, task("work", "a"))
        .unwrap()
        .task
        .id;
    assert!(store.add_comment("default", &actor, &id, " ").is_err());
    let cid = store.add_comment("default", &actor, &id, "hello").unwrap();
    assert_eq!(cid, 1);
    assert_eq!(
        store.list_comments("default", &id).unwrap()[0].author,
        "orchestrator"
    );
    let shown = store.build_worker_context("default", &actor, &id).unwrap();
    assert!(shown.contains("hello"));
    assert!(shown.contains("work"));

    let tenant_actor = KanbanActor::operator("a").with_tenant(Some("t1".to_owned()));
    let tenant_task = store
        .create_task("default", &tenant_actor, task("tenant", "a"))
        .unwrap()
        .task;
    assert_eq!(tenant_task.tenant.as_deref(), Some("t1"));
    assert!(store.get_task("default", &tenant_actor, &id).is_err());
    assert!(store.get_task("default", &actor, &tenant_task.id).is_ok());
    let listed = store
        .list_tasks(
            "default",
            &tenant_actor,
            &TaskQuery {
                limit: Some(10),
                ..TaskQuery::default()
            },
        )
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, tenant_task.id);
    let mut cross_tenant = task("cross", "a");
    cross_tenant.tenant = Some("t2".to_owned());
    assert!(
        store
            .create_task("default", &tenant_actor, cross_tenant)
            .is_err()
    );

    let attachment = store
        .store_attachment_bytes(
            "default",
            &actor,
            &id,
            "../../evil.txt",
            b"hello",
            Some("text/plain"),
            None,
        )
        .unwrap();
    assert_eq!(attachment.filename, "evil.txt");
    let stored = std::path::Path::new(&attachment.stored_path);
    assert!(stored.exists());
    assert!(
        stored.starts_with(
            dir.path()
                .canonicalize()
                .unwrap()
                .join("kanban/attachments/default")
                .join(&id)
        )
    );
    let listed = store.list_attachments("default", &actor, &id).unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        store
            .store_attachment_bytes("default", &actor, "t_missing", "x", b"x", None, None)
            .is_err()
    );
    let registered = store
        .register_attachment_path("default", &actor, &id, "link.txt", "/tmp/link.txt", None, 4)
        .unwrap();
    assert_eq!(registered.filename, "link.txt");
    assert_eq!(
        store
            .list_attachments("default", &actor, &id)
            .unwrap()
            .len(),
        2
    );
    assert!(
        store
            .store_attachment_bytes(
                "default",
                &actor,
                &id,
                "huge.bin",
                &vec![0u8; hermes_sqlite::MAX_ATTACHMENT_BYTES + 1],
                None,
                None,
            )
            .is_err()
    );
    // Events record the mutations with structured payloads.
    let kinds: Vec<String> = store
        .list_events("default", &id)
        .unwrap()
        .into_iter()
        .map(|event| event.kind)
        .collect();
    assert!(kinds.contains(&"created".to_owned()));
    assert!(kinds.contains(&"commented".to_owned()));
    assert!(kinds.contains(&"attached".to_owned()));
}

#[test]
fn boards_are_isolated_and_lists_are_bounded() {
    let (_dir, store) = store();
    let actor = operator();
    store.create_board("other", Some("Other Board")).unwrap();
    assert_eq!(store.list_boards().unwrap().len(), 2);
    let one = store
        .create_task("default", &actor, task("one", "a"))
        .unwrap()
        .task
        .id;
    for index in 0..5 {
        store
            .create_task("default", &actor, task(&format!("task {index}"), "a"))
            .unwrap();
    }
    assert!(store.get_task("other", &actor, &one).is_err());
    let page = store
        .list_tasks(
            "default",
            &actor,
            &TaskQuery {
                limit: Some(3),
                ..TaskQuery::default()
            },
        )
        .unwrap();
    assert_eq!(page.len(), 3);
    assert!(
        store
            .list_tasks(
                "default",
                &actor,
                &TaskQuery {
                    status: Some("bogus".to_owned()),
                    ..TaskQuery::default()
                }
            )
            .is_err()
    );
}
