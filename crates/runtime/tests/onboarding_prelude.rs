#![forbid(unsafe_code)]

//! Scripted onboarding prelude and turn-note injection in the native turn loop.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::reliability::ReliabilityPolicy;
use hermes_runtime::{
    AdapterError, ApprovalDecision, Model, PreludeStep, Session, TextOutput, ToolDispatcher,
    ToolEffect, ToolPreparation, TurnInjection, TurnInput, TurnLimits, prelude_call_id,
    run_turn_steered_with_policy_and_injection,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;
type Requests = Arc<Mutex<Vec<Vec<Message>>>>;
type Invocations = Arc<Mutex<Vec<ToolCall>>>;

struct Store {
    id: SessionId,
    history: History,
}

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.id
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.history.lock().unwrap().clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.history.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.history.lock().unwrap().push(result.clone());
        Ok(())
    }
}

struct Reader {
    seen: Requests,
}

#[async_trait]
impl Model for Reader {
    async fn reply(
        &mut self,
        transcript: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.seen.lock().unwrap().push(transcript.to_vec());
        Ok(ModelReply::Text {
            chunks: vec!["done".into()],
            reasoning: Vec::new(),
        })
    }
}

struct RecordingTool {
    calls: Invocations,
}

#[async_trait]
impl ToolDispatcher for RecordingTool {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::External))
    }

    async fn approve_external(&self, _session: &SessionId, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Approved
    }

    async fn invoke(&self, call: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        self.calls.lock().unwrap().push(call.clone());
        if call.name == "broken" {
            return Err(io::Error::other("tool failed").into());
        }
        Ok("card shown".into())
    }
}

fn limits() -> TurnLimits {
    TurnLimits {
        max_model_calls: 3,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

#[tokio::test]
async fn prelude_plays_before_the_first_model_call_and_turn_note_is_api_only() {
    let history = History::default();
    let seen = Requests::default();
    let calls = Invocations::default();
    let mut store = Store {
        id: SessionId::new_interactive(),
        history: Arc::clone(&history),
    };
    let mut model = Reader {
        seen: Arc::clone(&seen),
    };
    let tool = RecordingTool {
        calls: Arc::clone(&calls),
    };
    let session_id = store.id.as_str().to_owned();
    let arguments = json!({"beat": "name"});
    let expected_id = prelude_call_id(&session_id, "setup_beat", &arguments, 1);
    let injection = TurnInjection {
        turn_note: Some("Onboarding continues; the theme card is closed.".to_owned()),
        prelude: Some(PreludeStep {
            content: "Hi there".to_owned(),
            name: "setup_beat".to_owned(),
            arguments: arguments.clone(),
        }),
    };
    let (events, _receiver) = mpsc::channel(16);
    let committed = run_turn_steered_with_policy_and_injection(
        &mut store,
        &mut model,
        &tool,
        TurnInput::New("opening prompt".to_owned()),
        events,
        CancellationToken::new(),
        limits(),
        None,
        ReliabilityPolicy::legacy(),
        injection,
    )
    .await
    .unwrap();
    assert_eq!(committed.response, "done");

    // The tool ran before the first provider call with the deterministic call id.
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "setup_beat");
    assert_eq!(calls[0].arguments, arguments);
    assert_eq!(calls[0].id, expected_id);
    assert!(expected_id.starts_with("call_"));

    // The model sees the turn note appended to the user row, then the prelude rows.
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert!(
        matches!(&request[0], Message::User { content }
            if content == "opening prompt\n\nOnboarding continues; the theme card is closed."),
        "{request:?}"
    );
    assert!(
        matches!(&request[1], Message::AssistantToolCalls { calls, content, .. }
            if content.as_deref() == Some("Hi there")
                && calls.len() == 1
                && calls[0].id == expected_id),
        "{request:?}"
    );
    assert!(
        matches!(&request[2], Message::Tool { tool_call_id, content, .. }
            if tool_call_id == &expected_id && content == "card shown"),
        "{request:?}"
    );

    // Persisted rows keep the clean user message; the turn note never lands on disk.
    let persisted = history.lock().unwrap().clone();
    assert!(
        matches!(persisted.first(), Some(Message::User { content }) if content == "opening prompt"),
        "{persisted:?}"
    );
    assert!(
        persisted.iter().any(
            |message| matches!(message, Message::AssistantToolCalls { calls, .. }
                if calls.first().is_some_and(|call| call.id == expected_id))
        ),
        "{persisted:?}"
    );
    assert!(
        persisted
            .iter()
            .any(|message| matches!(message, Message::Tool { tool_call_id, .. } if tool_call_id == &expected_id)),
        "{persisted:?}"
    );
}

#[tokio::test]
async fn prelude_without_note_and_with_empty_greeting_still_runs_tool_call() {
    let history = History::default();
    let seen = Requests::default();
    let calls = Invocations::default();
    let mut store = Store {
        id: SessionId::new_interactive(),
        history: Arc::clone(&history),
    };
    let mut model = Reader {
        seen: Arc::clone(&seen),
    };
    let tool = RecordingTool {
        calls: Arc::clone(&calls),
    };
    let injection = TurnInjection {
        turn_note: Some("   ".to_owned()),
        prelude: Some(PreludeStep {
            content: String::new(),
            name: "setup_beat".to_owned(),
            arguments: json!({"beat": "name"}),
        }),
    };
    let (events, _receiver) = mpsc::channel(16);
    run_turn_steered_with_policy_and_injection(
        &mut store,
        &mut model,
        &tool,
        TurnInput::New("hi".to_owned()),
        events,
        CancellationToken::new(),
        limits(),
        None,
        ReliabilityPolicy::legacy(),
        injection,
    )
    .await
    .unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
    let requests = seen.lock().unwrap();
    assert!(
        matches!(&requests[0][0], Message::User { content } if content == "hi"),
        "{:?}",
        requests[0]
    );
    assert!(
        matches!(&requests[0][1], Message::AssistantToolCalls { calls, .. }
        if calls.first().is_some_and(|call| call.id == prelude_call_id(
            store.id.as_str(),
            "setup_beat",
            &json!({"beat": "name"}),
            1,
        ))),
        "{:?}",
        requests[0]
    );
}
