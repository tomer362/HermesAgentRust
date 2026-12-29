#![forbid(unsafe_code)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::{
    AdapterError, Model, Session, TextOutput, ToolDispatcher, ToolEffect, ToolPreparation,
    TurnInput, TurnLimits, run_turn,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;

struct Store(SessionId, History);

#[async_trait]
impl Session for Store {
    fn id(&self) -> &SessionId {
        &self.0
    }

    async fn load(&self) -> Result<Vec<Message>, AdapterError> {
        Ok(self.1.lock().unwrap().clone())
    }

    async fn append(&mut self, messages: &[Message]) -> Result<(), AdapterError> {
        self.1.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        unreachable!("replay-safe tools require no checkpoint")
    }

    async fn finish_tool(&mut self, _: &Message) -> Result<(), AdapterError> {
        unreachable!("replay-safe tools require no checkpoint")
    }
}

struct Script(Option<ModelReply>);

#[async_trait]
impl Model for Script {
    async fn reply(
        &mut self,
        _: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        Ok(self.0.take().expect("unexpected model request"))
    }
}

struct Tool {
    history: History,
    invoked: Mutex<Vec<String>>,
    fail_second: bool,
}

#[async_trait]
impl ToolDispatcher for Tool {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn invoke(&self, call: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        let history = self.history.lock().unwrap();
        assert!(
            matches!(&history[1], Message::AssistantToolCalls { calls, .. } if calls.len() == 2)
        );
        self.invoked.lock().unwrap().push(call.id.clone());
        if call.id == "second" {
            assert!(
                matches!(&history[2], Message::Tool { tool_call_id, .. } if tool_call_id == "first")
            );
            if self.fail_second {
                return Err(io::Error::other("fixture interrupted").into());
            }
        }
        Ok(call.id.clone())
    }
}

#[tokio::test]
async fn retry_uses_persisted_intent_and_skips_recorded_results() {
    let history = History::default();
    let id = SessionId::new_interactive();
    let mut store = Store(id.clone(), history.clone());
    let (events, mut receiver) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let limits = || TurnLimits {
        max_model_calls: 2,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    };
    let calls = ["first", "second"].map(|id| ToolCall {
        id: id.into(),
        name: "echo".into(),
        arguments: Default::default(),
    });
    let interrupted = Tool {
        history: history.clone(),
        invoked: Mutex::default(),
        fail_second: true,
    };
    let mut model = Script(Some(ModelReply::ToolCalls {
        reasoning: Vec::new(),
        calls: calls.to_vec(),
        content: None,
    }));
    let result = run_turn(
        &mut store,
        &mut model,
        &interrupted,
        TurnInput::New("hello".into()),
        events.clone(),
        cancel.clone(),
        limits(),
    )
    .await;
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("fixture interrupted")
    );
    assert_eq!(history.lock().unwrap().len(), 3);

    let mut reopened = Store(id, history.clone());
    let resumed = Tool {
        history: history.clone(),
        invoked: Mutex::default(),
        fail_second: false,
    };
    let result = run_turn(
        &mut reopened,
        &mut Script(Some(ModelReply::Text {
            reasoning: Vec::new(),
            chunks: vec!["done".into()],
        })),
        &resumed,
        TurnInput::Retry,
        events,
        cancel,
        limits(),
    )
    .await
    .unwrap();
    assert_eq!(result.response, "done");
    assert_eq!(*resumed.invoked.lock().unwrap(), ["second"]);
    assert_eq!(history.lock().unwrap().len(), 5);
    assert!(receiver.try_recv().is_ok());
}
