#![forbid(unsafe_code)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{EffectDisposition, Message, ModelReply, SessionId, ToolCall, TurnEvent};
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, Session, TextOutput, ToolDispatcher, ToolEffect,
    ToolPreparation, TurnInput, TurnLimits, run_turn,
};
use hermes_sqlite::SqliteSession;
use rusqlite::Connection;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct ModelStep {
    expected: Vec<Message>,
    reply: Option<ModelReply>,
}

#[async_trait]
impl Model for ModelStep {
    async fn reply(
        &mut self,
        messages: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        assert_eq!(messages, self.expected);
        Ok(self.reply.take().expect("unexpected model request"))
    }
}

struct ExternalTool {
    log: PathBuf,
    cancel_after_invoking: Option<CancellationToken>,
    approval_session: SessionId,
    cancel_during_approval: Option<CancellationToken>,
}

#[async_trait]
impl ToolDispatcher for ExternalTool {
    fn prepare(&self, call: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        if call.id == "out-of-scope" {
            return Ok(ToolPreparation::Blocked(
                "Denied by execution scope.".into(),
            ));
        }
        Ok(ToolPreparation::Ready(ToolEffect::External))
    }

    async fn approve_external(&self, session: &SessionId, call: &ToolCall) -> ApprovalDecision {
        assert_eq!(session, &self.approval_session);
        assert_ne!(
            call.id, "out-of-scope",
            "scope refusal must happen before approval"
        );
        if let Some(cancel) = &self.cancel_during_approval {
            cancel.cancel();
            std::future::pending::<()>().await;
        }
        match call.id.as_str() {
            "denied" => ApprovalDecision::Denied,
            _ => ApprovalDecision::Approved,
        }
    }

    async fn invoke(&self, call: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)?;
        writeln!(log, "{}", call.id)?;
        if let Some(cancel) = &self.cancel_after_invoking {
            cancel.cancel();
            std::future::pending::<()>().await;
        }
        Ok(format!("completed {}", call.id))
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "write_file".into(),
        arguments: serde_json::json!({}),
    }
}

fn limits() -> TurnLimits {
    TurnLimits {
        max_model_calls: 2,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

#[tokio::test]
async fn recovery_after_cancellation_or_failed_result_commit() {
    for cancel_during_call in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_path_buf();
        let id = SessionId::new_interactive();
        let mut session = SqliteSession::open(root.clone(), id.clone(), false)
            .await
            .unwrap();
        let database = Connection::open(root.join("sessions.sqlite3")).unwrap();
        if !cancel_during_call {
            // Abort between deleting the checkpoint and saving the result.
            database
                .execute_batch(
                    "CREATE TRIGGER fail_tool_result BEFORE INSERT ON messages
                     WHEN json_extract(NEW.payload, '$.role') = 'tool'
                     BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
                )
                .unwrap();
        }
        let log = root.join("external.log");
        let cancel = CancellationToken::new();
        let (events, _receiver) = mpsc::channel(16);
        let user = Message::User {
            content: "hello".into(),
        };
        let calls = vec![call("started"), call("waiting")];
        let mut model = ModelStep {
            expected: vec![user.clone()],
            reply: Some(ModelReply::ToolCalls {
                reasoning: Vec::new(),
                calls: calls.clone(),
                content: Some("I will inspect the result first.".into()),
            }),
        };
        let result = run_turn(
            &mut session,
            &mut model,
            &ExternalTool {
                log: log.clone(),
                cancel_after_invoking: cancel_during_call.then_some(cancel.clone()),
                approval_session: id.clone(),
                cancel_during_approval: None,
            },
            TurnInput::New("hello".into()),
            events.clone(),
            cancel,
            limits(),
        )
        .await;
        let error = result.err().unwrap().to_string();
        if cancel_during_call {
            assert_eq!(error, "turn cancelled");
        } else {
            assert!(error.contains("save tool result failed: injected failure"));
            database
                .execute_batch("DROP TRIGGER fail_tool_result")
                .unwrap();
        }
        drop(database);
        drop(session);

        let mut reopened = SqliteSession::open(root, id.clone(), true).await.unwrap();
        let mut expected = vec![
            user,
            Message::AssistantToolCalls {
                reasoning: Vec::new(),
                calls,
                content: Some("I will inspect the result first.".into()),
            },
        ];
        assert_eq!(reopened.load().await.unwrap(), expected);
        assert_eq!(
            reopened.started_tool().await.unwrap().as_deref(),
            Some("started")
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), "started\n");
        expected.extend([
            Message::Tool {
                tool_call_id: "started".into(),
                content: "[Orphan recovery: this tool may have executed before Hermes stopped; its effect is UNKNOWN. Inspect current state before retrying.]".into(),
                effect_disposition: Some(EffectDisposition::Unknown),
            },
            Message::Tool {
                tool_call_id: "waiting".into(),
                content: "completed waiting".into(),
                effect_disposition: None,
            },
        ]);
        let committed = run_turn(
            &mut reopened,
            &mut ModelStep {
                expected: expected.clone(),
                reply: Some(ModelReply::Text {
                    reasoning: Vec::new(),
                    chunks: vec!["done".into()],
                }),
            },
            &ExternalTool {
                log: log.clone(),
                cancel_after_invoking: None,
                approval_session: id.clone(),
                cancel_during_approval: None,
            },
            TurnInput::Retry,
            events,
            CancellationToken::new(),
            limits(),
        )
        .await
        .unwrap();
        assert_eq!(committed.response, "done");
        assert_eq!(fs::read_to_string(log).unwrap(), "started\nwaiting\n");
        assert_eq!(reopened.started_tool().await.unwrap(), None);
        expected.push(Message::Assistant {
            reasoning: Vec::new(),
            content: "done".into(),
        });
        assert_eq!(reopened.load().await.unwrap(), expected);
    }
}

struct Unattended;

#[async_trait]
impl ToolDispatcher for Unattended {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::External))
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        panic!("an unattended external call must not execute")
    }
}

#[tokio::test]
async fn cancellation_during_approval_leaves_no_execution_checkpoint() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let (events, mut receiver) = mpsc::channel(16);
    let user = Message::User {
        content: "hello".into(),
    };
    let request = ToolCall {
        // A model-provided approval flag must have no authority.
        arguments: serde_json::json!({"approved": true}),
        ..call("waiting")
    };
    let calls = vec![request];
    let log = root.join("external.log");
    let result = run_turn(
        &mut session,
        &mut ModelStep {
            expected: vec![user.clone()],
            reply: Some(ModelReply::ToolCalls {
                reasoning: Vec::new(),
                calls: calls.clone(),
                content: None,
            }),
        },
        &ExternalTool {
            log: log.clone(),
            cancel_after_invoking: None,
            approval_session: id.clone(),
            cancel_during_approval: Some(cancel.clone()),
        },
        TurnInput::New("hello".into()),
        events.clone(),
        cancel,
        limits(),
    )
    .await;
    assert!(matches!(result, Err(hermes_runtime::TurnError::Cancelled)));
    assert!(receiver.try_recv().is_err());
    assert!(!log.exists());
    assert_eq!(session.started_tool().await.unwrap(), None);
    drop(session);

    let mut reopened = SqliteSession::open(root, id, true).await.unwrap();
    let blocked = Message::Tool {
        tool_call_id: "waiting".into(),
        content: serde_json::json!({"error": "This tool call requires human approval, but no approval channel is available."}).to_string(),
        effect_disposition: Some(EffectDisposition::None),
    };
    let expected = vec![
        user,
        Message::AssistantToolCalls {
            reasoning: Vec::new(),
            calls,
            content: None,
        },
        blocked,
    ];
    assert_eq!(reopened.load().await.unwrap(), expected[..2]);
    run_turn(
        &mut reopened,
        &mut ModelStep {
            expected,
            reply: Some(ModelReply::Text {
                reasoning: Vec::new(),
                chunks: vec!["blocked".into()],
            }),
        },
        &Unattended,
        TurnInput::Retry,
        events,
        CancellationToken::new(),
        limits(),
    )
    .await
    .unwrap();
    assert_eq!(reopened.started_tool().await.unwrap(), None);
    assert!(matches!(receiver.try_recv(), Ok(TurnEvent::ToolBlocked { id }) if id == "waiting"));
    assert!(matches!(receiver.try_recv(), Ok(TurnEvent::Text { .. })));
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn scope_and_approval_refusals_precede_the_next_approved_call() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().to_path_buf();
    let id = SessionId::new_interactive();
    let mut session = SqliteSession::open(root.clone(), id.clone(), false)
        .await
        .unwrap();
    let (events, mut receiver) = mpsc::channel(16);
    let user = Message::User {
        content: "hello".into(),
    };
    let calls = vec![call("out-of-scope"), call("denied"), call("allowed")];
    let out_of_scope = Message::Tool {
        tool_call_id: "out-of-scope".into(),
        content: serde_json::json!({"error": "Denied by execution scope."}).to_string(),
        effect_disposition: Some(EffectDisposition::None),
    };
    let blocked = Message::Tool {
        tool_call_id: "denied".into(),
        content: serde_json::json!({"error": "The user denied approval for this tool call."})
            .to_string(),
        effect_disposition: Some(EffectDisposition::None),
    };
    let allowed = Message::Tool {
        tool_call_id: "allowed".into(),
        content: "completed allowed".into(),
        effect_disposition: None,
    };
    let log = root.join("external.log");
    let tools = ExternalTool {
        log: log.clone(),
        cancel_after_invoking: None,
        approval_session: id,
        cancel_during_approval: None,
    };
    let expected = vec![
        user.clone(),
        Message::AssistantToolCalls {
            reasoning: Vec::new(),
            calls: calls.clone(),
            content: None,
        },
        out_of_scope,
        blocked,
        allowed,
    ];
    // A one-request budget stops directly after dispatch and checks its durable results.
    let result = run_turn(
        &mut session,
        &mut ModelStep {
            expected: vec![user],
            reply: Some(ModelReply::ToolCalls {
                reasoning: Vec::new(),
                calls,
                content: None,
            }),
        },
        &tools,
        TurnInput::New("hello".into()),
        events.clone(),
        CancellationToken::new(),
        TurnLimits {
            max_model_calls: 1,
            ..limits()
        },
    )
    .await;
    assert!(matches!(result, Err(hermes_runtime::TurnError::Budget)));
    assert_eq!(session.load().await.unwrap(), expected);
    assert_eq!(session.started_tool().await.unwrap(), None);
    assert_eq!(fs::read_to_string(&log).unwrap(), "allowed\n");
    assert!(
        matches!(receiver.try_recv(), Ok(TurnEvent::ToolBlocked { id }) if id == "out-of-scope")
    );
    assert!(matches!(receiver.try_recv(), Ok(TurnEvent::ToolBlocked { id }) if id == "denied"));
    assert!(
        matches!(receiver.try_recv(), Ok(TurnEvent::ToolStarted { id, .. }) if id == "allowed")
    );
    assert!(matches!(receiver.try_recv(), Ok(TurnEvent::ToolFinished { id }) if id == "allowed"));
    assert!(receiver.try_recv().is_err());

    run_turn(
        &mut session,
        &mut ModelStep {
            expected,
            reply: Some(ModelReply::Text {
                reasoning: Vec::new(),
                chunks: vec!["done".into()],
            }),
        },
        &Unattended,
        TurnInput::Retry,
        events,
        CancellationToken::new(),
        limits(),
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(log).unwrap(), "allowed\n");
}
