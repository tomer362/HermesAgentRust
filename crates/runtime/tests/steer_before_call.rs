#![forbid(unsafe_code)]

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::{
    AdapterError, CommittedTurn, Model, Session, SteerQueue, TextOutput, ToolDispatcher,
    ToolEffect, ToolPreparation, TurnError, TurnInput, TurnLimits, run_turn_steered, steer_message,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;
type Requests = Arc<Mutex<Vec<Vec<Message>>>>;

struct Store {
    id: SessionId,
    history: History,
    fail_steer: bool,
}

fn is_steer(message: &Message) -> bool {
    matches!(message, Message::User { content } if content.contains("OUT-OF-BAND"))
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
        if self.fail_steer && messages.iter().any(is_steer) {
            return Err(io::Error::other("disk full").into());
        }
        self.history.lock().unwrap().extend_from_slice(messages);
        Ok(())
    }

    async fn started_tool(&self) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }

    async fn start_tool(&mut self, _: &str) -> Result<(), AdapterError> {
        Ok(())
    }

    async fn finish_tool(&mut self, _: &Message) -> Result<(), AdapterError> {
        Ok(())
    }
}

/// Answers with text and records each request; may queue a steer mid-call.
struct Reader {
    seen: Requests,
    steer_during_call: Option<(SteerQueue, &'static str)>,
}

#[async_trait]
impl Model for Reader {
    async fn reply(
        &mut self,
        transcript: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.seen.lock().unwrap().push(transcript.to_vec());
        if let Some((queue, text)) = &self.steer_during_call {
            queue.push(text);
        }
        Ok(ModelReply::Text {
            chunks: vec!["done".into()],
            reasoning: Vec::new(),
        })
    }
}

/// A tool that queues a steer while it runs.
struct SteeringTool(SteerQueue);

#[async_trait]
impl ToolDispatcher for SteeringTool {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        self.0.push("turn left");
        Ok("ok".into())
    }
}

fn interrupted_history() -> History {
    Arc::new(Mutex::new(vec![
        Message::User {
            content: "go".into(),
        },
        Message::AssistantToolCalls {
            calls: vec![ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                arguments: Default::default(),
            }],
            content: None,
            reasoning: Vec::new(),
        },
    ]))
}

fn limits() -> TurnLimits {
    TurnLimits {
        max_model_calls: 3,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

async fn run(
    store: &mut Store,
    model: &mut Reader,
    queue: &SteerQueue,
    input: TurnInput,
) -> Result<CommittedTurn, TurnError> {
    let (events, _receiver) = mpsc::channel(16);
    run_turn_steered(
        store,
        model,
        &SteeringTool(queue.clone()),
        input,
        events,
        CancellationToken::new(),
        limits(),
        Some(queue),
    )
    .await
}

fn store(history: &History, fail_steer: bool) -> Store {
    Store {
        id: SessionId::new_interactive(),
        history: history.clone(),
        fail_steer,
    }
}

#[tokio::test]
async fn steer_queued_before_a_model_call_lands_after_the_newest_tool_result() {
    let queue = SteerQueue::default();
    let history = interrupted_history();
    let seen = Requests::default();
    let mut model = Reader {
        seen: Arc::clone(&seen),
        steer_during_call: None,
    };
    // The resumed tool queues the steer; a retry has no post-batch drain, so only the
    // pre-call drain can put it in the first request.
    run(
        &mut store(&history, false),
        &mut model,
        &queue,
        TurnInput::Retry,
    )
    .await
    .unwrap();
    let requests = seen.lock().unwrap();
    let request = &requests[0];
    assert!(matches!(request[request.len() - 2], Message::Tool { .. }));
    let expected = steer_message("turn left");
    assert!(matches!(request.last(), Some(Message::User { content }) if *content == expected));
    assert!(
        history
            .lock()
            .unwrap()
            .iter()
            .any(|m| matches!(m, Message::User { content } if *content == expected))
    );
    assert_eq!(queue.drain(), None);
}

#[tokio::test]
async fn steer_during_a_toolless_call_stays_queued_for_handback() {
    let queue = SteerQueue::default();
    let history = History::default();
    let mut model = Reader {
        seen: Requests::default(),
        steer_during_call: Some((queue.clone(), "late")),
    };
    run(
        &mut store(&history, false),
        &mut model,
        &queue,
        TurnInput::New("hi".into()),
    )
    .await
    .unwrap();
    assert!(!history.lock().unwrap().iter().any(is_steer));
    assert_eq!(queue.drain().as_deref(), Some("late"));
}

#[tokio::test]
async fn a_failed_steer_write_requeues_the_text_and_writes_nothing() {
    let queue = SteerQueue::default();
    let history = interrupted_history();
    let mut model = Reader {
        seen: Requests::default(),
        steer_during_call: None,
    };
    let error = run(
        &mut store(&history, true),
        &mut model,
        &queue,
        TurnInput::Retry,
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("disk full"), "{error}");
    assert_eq!(queue.drain().as_deref(), Some("turn left"));
    assert!(!history.lock().unwrap().iter().any(is_steer));
}
