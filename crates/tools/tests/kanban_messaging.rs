use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{SessionId, ToolCall};
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_sqlite::{KanbanActor, KanbanStore, NewTask};
use hermes_tools::kanban::{KanbanContext, KanbanKind};
use hermes_tools::messaging::{
    AgentDelivery, MessageAgentTool, MessagingContext, PlatformMessenger, ReactToMessageTool,
    ReactionReceipt,
};
use hermes_tools::registry::{self, ApprovalPolicy, EffectClass};
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};
use tempfile::TempDir;

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

async fn invoke(tools: &Tools, name: &str, arguments: Value) -> Value {
    let raw = tools
        .invoke(&call("c", name, arguments), &[])
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

fn profile() -> TempDir {
    tempfile::tempdir().unwrap()
}

fn operator_context(profile: &std::path::Path) -> KanbanContext {
    KanbanContext {
        board: Some("default".to_owned()),
        actor: KanbanActor::operator("operator"),
        db_path: Some(profile.join("kanban.db")),
        attachments_root: Some(profile.join("attachments")),
    }
}

#[test]
fn registry_exposes_all_kanban_and_messaging_tools_with_metadata() {
    for name in hermes_tools::kanban::ALL_TOOLS {
        let metadata = registry::metadata(name).expect(name);
        assert_eq!(metadata.name, *name);
        assert_eq!(metadata.toolset, Some("kanban"));
        assert_eq!(
            metadata.read_only,
            hermes_tools::kanban::READ_ONLY_TOOLS.contains(name)
        );
        assert_eq!(
            metadata.effect,
            if metadata.read_only {
                EffectClass::ReadOnly
            } else {
                EffectClass::External
            }
        );
        assert_eq!(
            metadata.approval,
            if metadata.read_only {
                ApprovalPolicy::Auto
            } else {
                ApprovalPolicy::SelfChecked
            }
        );
    }
    for name in ["message_agent", "react_to_message"] {
        let metadata = registry::metadata(name).expect(name);
        assert_eq!(metadata.toolset, Some("messaging"));
        assert_eq!(metadata.effect, EffectClass::External);
        assert_eq!(metadata.approval, ApprovalPolicy::SelfChecked);
        assert!(!metadata.read_only);
    }
    assert!(registry::toolset_names().any(|name| name == "kanban"));
    assert!(registry::toolset_names().any(|name| name == "messaging"));
    assert!(Toolset::from_name("kanban").is_some());
    assert!(Toolset::from_name("messaging").is_some());
}

#[test]
fn kanban_definitions_and_visibility_follow_context() {
    let temp = profile();
    let tools = Tools::new(false, &[Toolset::KANBAN], None, temp.path())
        .with_kanban_context(operator_context(temp.path()));
    let names: Vec<String> = tools
        .definitions()
        .unwrap()
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), hermes_tools::kanban::ALL_TOOLS.len());
    for expected in hermes_tools::kanban::ALL_TOOLS {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected}"
        );
    }
    for definition in tools.definitions().unwrap() {
        assert!(
            definition["function"]["parameters"]["properties"]
                .get("board")
                .is_some()
        );
    }

    let worker_context = KanbanContext {
        board: None,
        actor: KanbanActor::worker("worker", "t_worker", Some(7), None),
        db_path: Some(temp.path().join("kanban.db")),
        attachments_root: None,
    };
    let worker = Tools::new(false, &[Toolset::KANBAN], None, temp.path())
        .with_kanban_context(worker_context.clone());
    assert!(worker.has_tool("kanban_show"));
    assert!(worker.has_tool("kanban_complete"));
    assert!(!worker.has_tool("kanban_list"));
    assert!(!worker.has_tool("kanban_unblock"));
    // The context API also adds the worker surface to a plain tool set.
    let promoted = Tools::new(false, &[], None, temp.path()).with_kanban_context(worker_context);
    assert!(promoted.has_tool("kanban_show"));
    assert!(!promoted.has_tool("kanban_list"));

    let delegated = Tools::new(
        false,
        &[Toolset::KANBAN, Toolset::MESSAGING],
        None,
        temp.path(),
    )
    .as_delegated_child();
    assert!(!delegated.has_tool("kanban_show"));
    assert!(!delegated.has_tool("message_agent"));
    assert!(!delegated.has_tool("react_to_message"));
    assert!(!delegated.selected_toolsets().contains(&Toolset::KANBAN));
}

#[tokio::test]
async fn kanban_tools_create_show_comment_complete_and_list() {
    let temp = profile();
    let tools = Tools::new(false, &[Toolset::KANBAN], None, temp.path())
        .with_kanban_context(operator_context(temp.path()));
    let created = invoke(
        &tools,
        "kanban_create",
        json!({
            "title": "Ship feature",
            "assignee": "worker",
            "body": "detail",
            "parents": [],
            "tenant": "t1",
            "priority": 3,
            "project": "proj",
            "max_runtime_seconds": 90,
            "idempotency_key": "ship-1"
        }),
    )
    .await;
    assert_eq!(created["ok"], true, "{created}");
    assert_eq!(created["status"], "ready");
    assert_eq!(created["project_id"], "proj");
    let task_id = created["task_id"].as_str().unwrap().to_owned();

    let again = invoke(
        &tools,
        "kanban_create",
        json!({
            "title": "ignored",
            "assignee": "worker",
            "project": "proj",
            "max_runtime_seconds": 90,
            "idempotency_key": "ship-1"
        }),
    )
    .await;
    assert_eq!(again["created"], false);
    assert_eq!(again["task_id"], task_id);

    let missing = invoke(&tools, "kanban_create", json!({"title": "x"})).await;
    assert!(missing["error"].as_str().unwrap().contains("assignee"));
    let unknown = invoke(
        &tools,
        "kanban_create",
        json!({"title": "x", "assignee": "w", "typo": true}),
    )
    .await;
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("unknown parameter")
    );

    let comment = invoke(
        &tools,
        "kanban_comment",
        json!({"task_id": task_id, "body": "looks good"}),
    )
    .await;
    assert_eq!(comment["ok"], true, "{comment}");
    assert_eq!(comment["comment_id"], 1);

    let shown = invoke(&tools, "kanban_show", json!({"task_id": task_id})).await;
    assert_eq!(shown["task"]["id"], task_id);
    assert_eq!(shown["comments"][0]["author"], "operator");
    assert_eq!(shown["comments"][0]["body"], "looks good");
    assert_eq!(shown["task"]["project_id"], "proj");
    assert_eq!(shown["task"]["max_runtime_seconds"], 90);
    assert!(
        shown["worker_context"]
            .as_str()
            .unwrap()
            .contains("looks good")
    );

    let completed = invoke(
        &tools,
        "kanban_complete",
        json!({"task_id": task_id, "summary": "done", "metadata": {"tests": 2}}),
    )
    .await;
    assert_eq!(completed["ok"], true, "{completed}");
    assert_eq!(completed["status"], "done");
    assert!(completed["run_id"].as_i64().is_some());
    assert_eq!(completed["attachments"], json!([]));

    let listed = invoke(&tools, "kanban_list", json!({"limit": 10})).await;
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["tasks"][0]["id"], task_id);
    assert_eq!(listed["truncated"], false);
    let bad_limit = invoke(&tools, "kanban_list", json!({"limit": 0})).await;
    assert!(bad_limit["error"].as_str().unwrap().contains("limit"));
    let bare_show = invoke(&tools, "kanban_show", json!({})).await;
    assert!(bare_show["current_task"].is_null());
    assert!(bare_show["hint"].as_str().unwrap().contains("kanban_list"));
}

#[tokio::test]
async fn kanban_worker_authz_and_goal_mode_gates() {
    let temp = profile();
    let store = KanbanStore::open_at(&temp.path().join("kanban.db")).unwrap();
    let operator = KanbanActor::operator("operator");
    let goal = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "goal".to_owned(),
                assignee: "worker".to_owned(),
                goal_mode: true,
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let other = store
        .create_task(
            "default",
            &operator,
            NewTask {
                title: "other".to_owned(),
                assignee: "worker".to_owned(),
                ..NewTask::default()
            },
        )
        .unwrap()
        .task;
    let run = store
        .claim_task("default", &goal.id, "worker", "lock", Some(60))
        .unwrap();
    let context = KanbanContext {
        board: Some("default".to_owned()),
        actor: KanbanActor::worker("worker", &goal.id, Some(run.id), None),
        db_path: Some(temp.path().join("kanban.db")),
        attachments_root: None,
    };
    let tools =
        Tools::new(false, &[Toolset::KANBAN], None, temp.path()).with_kanban_context(context);
    assert!(!tools.has_tool("kanban_list"));
    assert!(!tools.has_tool("kanban_unblock"));
    // Worker defaults task_id to its own assigned task.
    let shown = invoke(&tools, "kanban_show", json!({})).await;
    assert_eq!(shown["task"]["id"], goal.id);
    assert_eq!(shown["task"]["goal_mode"], true);
    // Mutating another task is refused.
    let refused = invoke(&tools, "kanban_heartbeat", json!({"task_id": other.id})).await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("scoped to task")
    );
    // Goal-mode tasks may only block with external blocker kinds.
    let blocked = invoke(
        &tools,
        "kanban_block",
        json!({"reason": "stuck", "kind": "transient"}),
    )
    .await;
    assert!(blocked["error"].as_str().unwrap().contains("goal_mode"));
    let scheduled = invoke(&tools, "kanban_schedule", json!({"reason": "later"})).await;
    assert!(scheduled["error"].as_str().unwrap().contains("goal_mode"));
    let blocked = invoke(
        &tools,
        "kanban_block",
        json!({"reason": "need owner", "kind": "needs_input"}),
    )
    .await;
    assert_eq!(blocked["ok"], true, "{blocked}");
    assert_eq!(blocked["status"], "blocked");
    assert_eq!(blocked["block_kind"], "needs_input");
    // Comments require an explicit task id even for workers.
    let comment = invoke(&tools, "kanban_comment", json!({"body": "note"})).await;
    assert!(
        comment["error"]
            .as_str()
            .unwrap()
            .contains("task_id is required")
    );
    let comment = invoke(
        &tools,
        "kanban_comment",
        json!({"task_id": other.id, "body": "handoff"}),
    )
    .await;
    assert_eq!(comment["ok"], true, "{comment}");
}

#[tokio::test]
async fn kanban_attach_validates_base64_and_attachment_listing() {
    let temp = profile();
    let tools = Tools::new(false, &[Toolset::KANBAN], None, temp.path())
        .with_kanban_context(operator_context(temp.path()));
    let created = invoke(
        &tools,
        "kanban_create",
        json!({"title": "attach", "assignee": "worker"}),
    )
    .await;
    let task_id = created["task_id"].as_str().unwrap();
    let bad = invoke(
        &tools,
        "kanban_attach",
        json!({
            "task_id": task_id,
            "filename": "x.txt",
            "content_base64": "not base64!"
        }),
    )
    .await;
    assert!(bad["error"].as_str().unwrap().contains("base64"));
    let attached = invoke(
        &tools,
        "kanban_attach",
        json!({
            "task_id": task_id,
            "filename": "../report.txt",
            "content_base64": "aGVsbG8=",
            "content_type": "text/plain"
        }),
    )
    .await;
    assert_eq!(attached["ok"], true, "{attached}");
    assert_eq!(attached["size"], 5);
    let listed = invoke(&tools, "kanban_attachments", json!({"task_id": task_id})).await;
    assert_eq!(listed["attachments"][0]["filename"], "report.txt");
    assert!(
        std::path::Path::new(listed["attachments"][0]["stored_path"].as_str().unwrap()).exists()
    );
    let blocked_url = invoke(
        &tools,
        "kanban_attach_url",
        json!({"task_id": task_id, "url": "file:///etc/passwd"}),
    )
    .await;
    assert!(
        blocked_url["error"]
            .as_str()
            .unwrap()
            .contains("unsupported URL scheme")
    );
    let loopback = invoke(
        &tools,
        "kanban_attach_url",
        json!({"task_id": task_id, "url": "http://127.0.0.1:1/x"}),
    )
    .await;
    assert!(loopback["error"].as_str().unwrap().contains("SSRF"));
}

#[tokio::test]
async fn kanban_link_and_review_tools_report_state() {
    let temp = profile();
    let tools = Tools::new(false, &[Toolset::KANBAN], None, temp.path())
        .with_kanban_context(operator_context(temp.path()));
    let parent = invoke(
        &tools,
        "kanban_create",
        json!({"title": "parent", "assignee": "worker"}),
    )
    .await["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = invoke(
        &tools,
        "kanban_create",
        json!({"title": "child", "assignee": "worker"}),
    )
    .await["task_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let linked = invoke(
        &tools,
        "kanban_link",
        json!({"parent_id": parent, "child_id": child}),
    )
    .await;
    assert_eq!(linked["ok"], true, "{linked}");
    assert_eq!(linked["gated"], true);
    assert_eq!(linked["gated_by"], parent);
    let self_link = invoke(
        &tools,
        "kanban_link",
        json!({"parent_id": parent, "child_id": parent}),
    )
    .await;
    assert!(
        self_link["error"]
            .as_str()
            .unwrap()
            .contains("depend on itself")
    );
    let parent_task = invoke(&tools, "kanban_show", json!({"task_id": parent})).await;
    assert_eq!(parent_task["children"][0], child);
    assert_eq!(parent_task["task"]["status"], "ready");
    let blocked = invoke(&tools, "kanban_unblock", json!({"task_id": child})).await;
    assert!(blocked["error"].as_str().unwrap().contains("not blocked"));
}

#[tokio::test]
async fn dispatcher_effects_and_approval_for_kanban_and_messaging() {
    let temp = profile();
    let session: SessionId = "s1".parse().unwrap();
    let tools = Tools::new(
        false,
        &[Toolset::KANBAN, Toolset::MESSAGING],
        None,
        temp.path(),
    )
    .with_kanban_context(operator_context(temp.path()));
    for (name, replay_safe) in [
        ("kanban_show", true),
        ("kanban_attachments", true),
        ("kanban_create", false),
        ("kanban_complete", false),
    ] {
        let preparation = tools
            .prepare(&call("c", name, json!({"title": "x", "assignee": "y"})))
            .unwrap();
        match preparation {
            ToolPreparation::Ready(actual) => {
                assert_eq!(
                    matches!(actual, ToolEffect::ReplaySafe),
                    replay_safe,
                    "{name}"
                );
            }
            ToolPreparation::Blocked(error) => panic!("{name} blocked: {error}"),
        }
    }
    assert_eq!(
        tools
            .approve_external(&session, &call("c", "kanban_create", json!({})))
            .await,
        ApprovalDecision::Approved
    );
    // Messaging tools fail closed until a platform bridge is attached.
    let call_msg = call("c", "message_agent", json!({"target": "x"}));
    assert!(matches!(
        tools.prepare(&call_msg).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    assert_eq!(
        tools.approve_external(&session, &call_msg).await,
        ApprovalDecision::Unavailable
    );
    let messenger = Arc::new(FakeMessenger::default());
    let bridged = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_platform_messaging(
            messenger,
            MessagingContext {
                agent_name: "operator".to_owned(),
                allowed_targets: vec!["telegram:1".to_owned()],
                ..MessagingContext::default()
            },
        );
    assert_eq!(
        bridged.approve_external(&session, &call_msg).await,
        ApprovalDecision::Approved
    );
}

#[derive(Default)]
struct FakeMessenger {
    sent: Mutex<Vec<(String, String, bool)>>,
    reactions: Mutex<Vec<(String, String, String, String)>>,
    fail_target: Option<String>,
}

#[async_trait]
impl PlatformMessenger for FakeMessenger {
    async fn send_agent_message(
        &self,
        target: &str,
        body: &str,
        expects_reply: bool,
    ) -> Result<AgentDelivery, String> {
        if self.fail_target.as_deref() == Some(target) {
            return Err("platform rejected message".to_owned());
        }
        self.sent
            .lock()
            .unwrap()
            .push((target.to_owned(), body.to_owned(), expects_reply));
        Ok(AgentDelivery {
            target: target.to_owned(),
            platform: Some("telegram".to_owned()),
            chat_id: Some("1".to_owned()),
            message_id: Some("m1".to_owned()),
        })
    }

    async fn react(
        &self,
        platform: &str,
        chat_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<ReactionReceipt, String> {
        self.reactions.lock().unwrap().push((
            platform.to_owned(),
            chat_id.to_owned(),
            message_id.to_owned(),
            emoji.to_owned(),
        ));
        Ok(ReactionReceipt {
            platform: platform.to_owned(),
            chat_id: chat_id.to_owned(),
            message_id: message_id.to_owned(),
            emoji: emoji.to_owned(),
            removed: emoji.is_empty(),
        })
    }
}

#[tokio::test]
async fn message_agent_enforces_allowlist_limits_and_delivers_envelope() {
    let temp = profile();
    let messenger = Arc::new(FakeMessenger::default());
    let context = MessagingContext {
        agent_name: "tester".to_owned(),
        allowed_targets: vec!["telegram:1".to_owned(), "discord:2".to_owned()],
        ..MessagingContext::default()
    };
    let tools = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_platform_messaging(messenger.clone(), context.clone());
    let result = invoke(
        &tools,
        "message_agent",
        json!({
            "target": "telegram:1",
            "message": " please review ",
            "constraints": "be brief",
            "expecting": "a yes/no answer",
            "expects_reply": "false"
        }),
    )
    .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["status"], "sent");
    assert_eq!(result["expects_reply"], false);
    assert_eq!(result["deliveries"].as_array().unwrap().len(), 1);
    {
        let sent = messenger.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0]
                .1
                .starts_with("Message from tester: [no reply needed] ")
        );
        assert!(sent[0].1.contains("please review"));
        assert!(sent[0].1.contains("Constraints: be brief"));
        assert!(sent[0].1.contains("Reply needed: a yes/no answer"));
        assert!(!sent[0].2);
    }

    let fanout = invoke(
        &tools,
        "message_agent",
        json!({"target": "telegram:1, discord:2", "message": "hello"}),
    )
    .await;
    assert_eq!(fanout["ok"], true);
    assert_eq!(fanout["deliveries"].as_array().unwrap().len(), 2);
    assert_eq!(fanout["expects_reply"], true);

    for (arguments, needle) in [
        (json!({"target": "slack:9", "message": "x"}), "allowlist"),
        (json!({"target": "telegram:1"}), "message is required"),
        (json!({"target": "", "message": "x"}), "target is required"),
        (
            json!({"target": "telegram:1", "message": "x", "cancel": "msg_1"}),
            "cancel is not supported",
        ),
        (
            json!({"target": "telegram:1", "message": "x", "typo": 1}),
            "unknown parameter",
        ),
        (
            json!({"target": "telegram:1", "message": "x".repeat(16001)}),
            "too long",
        ),
        (
            json!({
                "target": "telegram:1,discord:2,a:1,a:2,a:3,a:4,a:5,a:6,a:7",
                "message": "x"
            }),
            "Too many targets",
        ),
    ] {
        let result = invoke(&tools, "message_agent", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains(needle),
            "expected {needle} in {result}"
        );
    }

    let no_allowlist = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_platform_messaging(messenger.clone(), MessagingContext::default());
    let result = invoke(
        &no_allowlist,
        "message_agent",
        json!({"target": "telegram:1", "message": "hi"}),
    )
    .await;
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("no agent targets are allowlisted")
    );

    let no_bridge = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_messaging_context(context.clone());
    let result = invoke(
        &no_bridge,
        "message_agent",
        json!({"target": "telegram:1", "message": "hi"}),
    )
    .await;
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("no platform messaging bridge")
    );
}

#[tokio::test]
async fn react_to_message_defaults_to_current_and_gates_explicit_targets() {
    let temp = profile();
    let messenger = Arc::new(FakeMessenger::default());
    let context = MessagingContext {
        agent_name: "tester".to_owned(),
        allowed_targets: vec!["discord:2".to_owned()],
        current_platform: Some("telegram".to_owned()),
        current_chat_id: Some("1".to_owned()),
        current_message_id: Some("m1".to_owned()),
        ..MessagingContext::default()
    };
    let tools = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_platform_messaging(messenger.clone(), context.clone());
    let reacted = invoke(&tools, "react_to_message", json!({"emoji": "👍"})).await;
    assert_eq!(reacted["success"], true, "{reacted}");
    assert_eq!(reacted["emoji"], "👍");
    assert_eq!(reacted["removed"], false);
    {
        let calls = messenger.reactions.lock().unwrap();
        assert_eq!(
            calls[0],
            (
                "telegram".to_owned(),
                "1".to_owned(),
                "m1".to_owned(),
                "👍".to_owned()
            )
        );
    }
    let removed = invoke(&tools, "react_to_message", json!({"emoji": ""})).await;
    assert_eq!(removed["success"], true);
    assert_eq!(removed["removed"], true);
    let explicit = invoke(
        &tools,
        "react_to_message",
        json!({
            "emoji": "🔥",
            "platform": "discord",
            "chat_id": "2",
            "message_id": "m2"
        }),
    )
    .await;
    assert_eq!(explicit["success"], true, "{explicit}");
    let denied = invoke(
        &tools,
        "react_to_message",
        json!({
            "emoji": "🔥",
            "platform": "discord",
            "chat_id": "9",
            "message_id": "m2"
        }),
    )
    .await;
    assert!(
        denied["error"]
            .as_str()
            .unwrap()
            .contains("not allowlisted")
    );
    for (arguments, needle) in [
        (json!({}), "emoji is required"),
        (json!({"emoji": "x".repeat(65)}), "invalid or too long"),
        (json!({"emoji": "👍", "messages_back": 1}), "messages_back"),
        (json!({"emoji": "👍", "typo": true}), "unknown parameter"),
    ] {
        let result = invoke(&tools, "react_to_message", arguments).await;
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains(needle),
            "expected {needle} in {result}"
        );
    }

    let no_current = Tools::new(false, &[Toolset::MESSAGING], None, temp.path())
        .with_platform_messaging(messenger.clone(), MessagingContext::default());
    let result = invoke(&no_current, "react_to_message", json!({"emoji": "👍"})).await;
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("no active platform message")
    );

    let no_bridge =
        Tools::new(false, &[Toolset::MESSAGING], None, temp.path()).with_messaging_context(context);
    let result = invoke(&no_bridge, "react_to_message", json!({"emoji": "👍"})).await;
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("no platform messaging bridge")
    );
}

#[test]
fn messaging_definitions_have_closed_schemas() {
    let agent = hermes_tools::messaging::message_agent_definition();
    assert_eq!(agent["name"], "message_agent");
    assert_eq!(agent["parameters"]["required"], json!(["target"]));
    assert_eq!(agent["parameters"]["additionalProperties"], false);
    assert!(agent["parameters"]["properties"].get("cancel").is_some());
    let react = hermes_tools::messaging::react_to_message_definition();
    assert_eq!(react["name"], "react_to_message");
    assert_eq!(react["parameters"]["required"], json!(["emoji"]));
    assert_eq!(react["parameters"]["additionalProperties"], false);
    // Construction types remain usable directly.
    let _ = MessageAgentTool::new(MessagingContext::default());
    let _ = ReactToMessageTool::new(MessagingContext::default());
    let _ = KanbanKind::Show;
}
