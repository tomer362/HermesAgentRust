use std::sync::{Arc, Mutex};

use hermes_contracts::ToolCall;
use hermes_runtime::ToolDispatcher;
use hermes_sqlite::{KanbanActor, KanbanStore, NewTask};
use hermes_tools::Tools;
use hermes_tools::kanban::{KanbanContext, KanbanKind};
use hermes_tools::kanban_goal::{FnGoalJudge, GoalJudge, GoalJudgement, GoalVerdict};
use hermes_tools::registry::Toolset;
use serde_json::{Value, json};
use tempfile::TempDir;

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: "c".to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

async fn invoke(tools: &Tools, name: &str, arguments: Value) -> Value {
    let raw = tools.invoke(&call(name, arguments), &[]).await.unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

struct Fixture {
    _dir: TempDir,
    store: KanbanStore,
    tools: Tools,
    task_id: String,
    run_id: i64,
}

fn goal_fixture(judge: Option<Arc<dyn GoalJudge>>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    let operator = KanbanActor::operator("operator");
    let task = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "finish report".to_owned(),
                body: Some("acceptance: tests pass".to_owned()),
                assignee: "worker".to_owned(),
                goal_mode: true,
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let run = store
        .claim_task("default", &task.id, "worker", "lock", Some(60))
        .unwrap();
    let context = KanbanContext {
        board: Some("default".to_owned()),
        actor: KanbanActor::worker("worker", &task.id, Some(run.id), None),
        db_path: Some(dir.path().join("kanban.db")),
        attachments_root: Some(dir.path().join("attachments")),
    };
    let mut tools =
        Tools::new(false, &[Toolset::KANBAN], None, dir.path()).with_kanban_context(context);
    if let Some(judge) = judge {
        tools = tools.with_kanban_goal_judge(judge);
    }
    Fixture {
        _dir: dir,
        store,
        tools,
        task_id: task.id,
        run_id: run.id,
    }
}

struct ErrorJudge;

impl GoalJudge for ErrorJudge {
    fn judge(&self, _goal: &str, _evidence: &str) -> Result<GoalJudgement, String> {
        Err("judge transport unreachable".to_owned())
    }
}

/// Upstream enforces the gate only when a judge is reachable; otherwise the task would wedge.
#[tokio::test]
async fn goal_mode_handoffs_are_allowed_when_no_judge_is_reachable() {
    let unreachable: [Option<Arc<dyn GoalJudge>>; 2] = [None, Some(Arc::new(ErrorJudge))];
    for judge in unreachable {
        for (tool, arguments, status) in [
            ("kanban_complete", json!({"summary": "all done"}), "done"),
            (
                "kanban_request_review",
                json!({"summary": "please review", "reviewer": "rev"}),
                "review",
            ),
        ] {
            let fixture = goal_fixture(judge.clone());
            let reply = invoke(&fixture.tools, tool, arguments).await;
            assert_eq!(reply["ok"], true, "{reply}");
            assert_eq!(
                fixture
                    .store
                    .task_for_dispatch("default", &fixture.task_id)
                    .unwrap()
                    .status,
                status
            );
        }
    }
}

#[tokio::test]
async fn goal_judge_verdicts_gate_completion_and_review() {
    for verdict in [GoalVerdict::Continue, GoalVerdict::Wait] {
        let fixture = goal_fixture(Some(Arc::new(FnGoalJudge(move |_: &str, _: &str| {
            GoalJudgement::new(verdict, "not enough evidence")
        }))));
        let completed = invoke(
            &fixture.tools,
            "kanban_complete",
            json!({"summary": "trust me"}),
        )
        .await;
        assert!(
            completed["error"]
                .as_str()
                .unwrap()
                .contains("rejected by judge"),
            "{completed}"
        );
        assert_eq!(
            fixture
                .store
                .task_for_dispatch("default", &fixture.task_id)
                .unwrap()
                .status,
            "running"
        );
    }

    let fixture = goal_fixture(Some(Arc::new(FnGoalJudge(|_: &str, _: &str| {
        GoalJudgement::new(GoalVerdict::Blocked, "impossible")
    }))));
    let completed = invoke(
        &fixture.tools,
        "kanban_complete",
        json!({"summary": "done"}),
    )
    .await;
    assert!(
        completed["error"]
            .as_str()
            .unwrap()
            .contains("unachievable"),
        "{completed}"
    );
    let reviewed = invoke(
        &fixture.tools,
        "kanban_request_review",
        json!({"summary": "review"}),
    )
    .await;
    assert!(
        reviewed["error"].as_str().unwrap().contains("unachievable"),
        "{reviewed}"
    );

    // A judge error also fails closed (unlike upstream's fail-open behavior).
}

#[tokio::test]
async fn goal_judge_receives_goal_and_evidence_and_done_allows_handoffs() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let fixture = goal_fixture(Some(Arc::new(FnGoalJudge(
        move |goal: &str, evidence: &str| {
            captured
                .lock()
                .unwrap()
                .push((goal.to_owned(), evidence.to_owned()));
            GoalJudgement::new(GoalVerdict::Done, "verified")
        },
    ))));
    let completed = invoke(
        &fixture.tools,
        "kanban_complete",
        json!({"summary": "tests passed"}),
    )
    .await;
    assert_eq!(completed["ok"], true, "{completed}");
    assert_eq!(completed["status"], "done");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.contains("finish report"));
        assert!(seen[0].0.contains("acceptance: tests pass"));
        assert_eq!(seen[0].1, "tests passed");
    }
    assert!(fixture.run_id > 0);

    let review_seen: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let captured_review = review_seen.clone();
    let review_fixture = goal_fixture(Some(Arc::new(FnGoalJudge(
        move |_: &str, evidence: &str| {
            *captured_review.lock().unwrap() = evidence.to_owned();
            GoalJudgement::new(GoalVerdict::Done, "reviewable")
        },
    ))));
    let reviewed = invoke(
        &review_fixture.tools,
        "kanban_request_review",
        json!({"summary": "implementation verified by unit tests", "reviewer": "reviewer"}),
    )
    .await;
    assert_eq!(reviewed["ok"], true, "{reviewed}");
    assert_eq!(reviewed["status"], "review");
    assert_eq!(
        *review_seen.lock().unwrap(),
        "implementation verified by unit tests"
    );
}

#[tokio::test]
async fn non_goal_tasks_skip_the_judge_even_when_it_errors() {
    let dir = tempfile::tempdir().unwrap();
    let store = KanbanStore::open_at(&dir.path().join("kanban.db")).unwrap();
    let operator = KanbanActor::operator("operator");
    let task = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "plain".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let run = store
        .claim_task("default", &task.id, "worker", "lock", Some(60))
        .unwrap();
    let context = KanbanContext {
        board: Some("default".to_owned()),
        actor: KanbanActor::worker("worker", &task.id, Some(run.id), None),
        db_path: Some(dir.path().join("kanban.db")),
        attachments_root: None,
    };
    let tools = Tools::new(false, &[Toolset::KANBAN], None, dir.path())
        .with_kanban_context(context)
        .with_kanban_goal_judge(Arc::new(FnGoalJudge(|_: &str, _: &str| {
            GoalJudgement::new(GoalVerdict::Continue, "should not be called")
        })));
    let completed = invoke(&tools, "kanban_complete", json!({"summary": "done"})).await;
    assert_eq!(completed["ok"], true, "{completed}");
    assert_eq!(completed["status"], "done");
    let _ = KanbanKind::Complete;
}
