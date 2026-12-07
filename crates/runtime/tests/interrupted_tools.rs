#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_contracts::{EffectDisposition, Message, SessionId, ToolCall};
use hermes_runtime::{AdapterError, Session, TurnError, settle_interrupted_tools};

#[derive(Clone, Default)]
struct Store {
    history: Arc<Mutex<Vec<Message>>>,
    started: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        static ID: std::sync::OnceLock<SessionId> = std::sync::OnceLock::new();
        ID.get_or_init(|| "s".parse().unwrap())
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.history.lock().unwrap().clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.history.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(self.started.lock().unwrap().clone())
    }

    async fn start_tool(&mut self, call_id: &str) -> Result<(), AdapterError> {
        *self.started.lock().unwrap() = Some(call_id.to_owned());
        Ok(())
    }

    async fn finish_tool(&mut self, result: &Message) -> Result<(), AdapterError> {
        self.history.lock().unwrap().push(result.clone());
        *self.started.lock().unwrap() = None;
        Ok(())
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: "terminal".to_owned(),
        arguments: serde_json::json!({}),
    }
}

fn disposition(message: &Message) -> Option<EffectDisposition> {
    match message {
        Message::Tool {
            effect_disposition, ..
        } => *effect_disposition,
        _ => None,
    }
}

#[tokio::test]
async fn unanswered_calls_are_closed_and_started_effects_marked_unknown() {
    let mut store = Store::default();
    store.history.lock().unwrap().extend([
        Message::User {
            content: "go".into(),
        },
        Message::AssistantToolCalls {
            content: None,
            calls: vec![call("a"), call("b"), call("c")],
            reasoning: Vec::new(),
        },
        Message::Tool {
            tool_call_id: "a".into(),
            content: "done".into(),
            effect_disposition: None,
        },
    ]);
    store.start_tool("b").await.unwrap();
    let closed = settle_interrupted_tools(&mut store, "interrupted")
        .await
        .unwrap();
    assert_eq!(closed, 2);
    let history = store.history.lock().unwrap().clone();
    assert_eq!(history.len(), 5);
    assert_eq!(disposition(&history[3]), Some(EffectDisposition::Unknown));
    assert_eq!(disposition(&history[4]), Some(EffectDisposition::None));
    assert!(
        matches!(&history[4], Message::Tool { content, .. } if content.contains("interrupted"))
    );
    assert!(store.started.lock().unwrap().is_none());
    // Nothing is left to close.
    assert_eq!(settle_interrupted_tools(&mut store, "x").await.unwrap(), 0);
}

#[tokio::test]
async fn a_finished_or_empty_session_is_left_alone() {
    let mut store = Store::default();
    assert_eq!(settle_interrupted_tools(&mut store, "x").await.unwrap(), 0);
    store.history.lock().unwrap().extend([
        Message::User {
            content: "hi".into(),
        },
        Message::Tool {
            tool_call_id: "stray".into(),
            content: String::new(),
            effect_disposition: None,
        },
    ]);
    // No tool batch after the last user message: nothing to close.
    assert_eq!(settle_interrupted_tools(&mut store, "x").await.unwrap(), 0);
    // A batch with more results than calls is reported, not papered over.
    store.history.lock().unwrap().extend([
        Message::AssistantToolCalls {
            content: None,
            calls: vec![call("a")],
            reasoning: Vec::new(),
        },
        Message::Tool {
            tool_call_id: "a".into(),
            content: String::new(),
            effect_disposition: None,
        },
        Message::Tool {
            tool_call_id: "a".into(),
            content: String::new(),
            effect_disposition: None,
        },
    ]);
    assert!(matches!(
        settle_interrupted_tools(&mut store, "x").await,
        Err(TurnError::InvalidToolHistory)
    ));
}
