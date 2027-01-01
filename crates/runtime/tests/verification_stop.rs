#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall, TurnEvent};
use hermes_runtime::{
    AdapterError, Model, Session, TextOutput, ToolDispatcher, ToolEffect, ToolPreparation,
    TurnInput, TurnLimits, run_turn,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;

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

    async fn finish_tool(&mut self, _: &Message) -> Result<(), AdapterError> {
        Ok(())
    }
}

struct ScriptedModel {
    replies: VecDeque<ModelReply>,
    requests: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl Model for ScriptedModel {
    async fn reply(
        &mut self,
        transcript: &[Message],
        _: &mut TextOutput<'_>,
    ) -> Result<ModelReply, AdapterError> {
        self.requests.lock().unwrap().push(transcript.to_vec());
        self.replies
            .pop_front()
            .ok_or_else(|| std::io::Error::other("script exhausted").into())
    }
}

struct NudgeTools {
    responses: Mutex<VecDeque<Option<String>>>,
    attempts: Mutex<Vec<usize>>,
    sessions: Mutex<Vec<String>>,
}

impl NudgeTools {
    fn new(responses: Vec<Option<&str>>) -> Self {
        Self {
            responses: Mutex::new(
                responses
                    .into_iter()
                    .map(|response| response.map(str::to_owned))
                    .collect(),
            ),
            attempts: Mutex::new(Vec::new()),
            sessions: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ToolDispatcher for NudgeTools {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn invoke(&self, _: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        Ok(String::new())
    }

    fn verification_stop_nudge(&self, session_id: &str, attempts: usize) -> Option<String> {
        self.attempts.lock().unwrap().push(attempts);
        self.sessions.lock().unwrap().push(session_id.to_owned());
        self.responses.lock().unwrap().pop_front().flatten()
    }
}

fn text_reply(text: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![text.to_owned()],
        reasoning: Vec::new(),
    }
}

fn limits(max_model_calls: usize) -> TurnLimits {
    TurnLimits {
        max_model_calls,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

async fn run_scripted(
    replies: Vec<&str>,
    tool_responses: Vec<Option<&str>>,
    max_model_calls: usize,
) -> (
    Result<hermes_runtime::CommittedTurn, hermes_runtime::TurnError>,
    Arc<Mutex<Vec<Vec<Message>>>>,
    History,
    NudgeTools,
) {
    let history = History::default();
    let session_id = SessionId::new_interactive();
    let mut session = Store {
        id: session_id.clone(),
        history: Arc::clone(&history),
    };
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut model = ScriptedModel {
        replies: replies.into_iter().map(text_reply).collect(),
        requests: Arc::clone(&requests),
    };
    let tools = NudgeTools::new(tool_responses);
    let (events, _receiver) = mpsc::channel::<TurnEvent>(32);
    let result = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("edit changed.py".into()),
        events,
        CancellationToken::new(),
        limits(max_model_calls),
    )
    .await;
    (result, requests, history, tools)
}

#[tokio::test]
async fn nudge_continues_the_turn_with_candidate_and_synthetic_user_row() {
    let (result, requests, history, tools) = run_scripted(
        vec!["candidate one", "verified final"],
        vec![Some("run the tests"), None],
        3,
    )
    .await;
    let committed = result.expect("turn committed");
    assert_eq!(committed.response, "verified final");
    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert!(second.iter().any(|message| matches!(
        message,
        Message::Assistant { content, .. } if content == "candidate one"
    )));
    assert!(second.iter().any(|message| matches!(
        message,
        Message::User { content } if content == "run the tests"
    )));
    // The synthetic continuation scaffolding is not persisted as durable history.
    let history = history.lock().unwrap().clone();
    assert_eq!(history.len(), 2);
    assert!(matches!(&history[0], Message::User { content } if content == "edit changed.py"));
    assert!(
        matches!(&history[1], Message::Assistant { content, .. } if content == "verified final")
    );
    assert_eq!(*tools.attempts.lock().unwrap(), vec![0, 1]);
    let sessions = tools.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0], sessions[1]);
    assert!(!sessions[0].is_empty());
}

#[tokio::test]
async fn nudge_is_skipped_on_the_last_allowed_model_call() {
    let (result, requests, history, tools) =
        run_scripted(vec!["only candidate"], vec![Some("run the tests")], 1).await;
    let committed = result.expect("candidate committed without a budget error");
    assert_eq!(committed.response, "only candidate");
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(tools.attempts.lock().unwrap().is_empty());
    assert_eq!(history.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn nudge_attempts_are_passed_through_and_final_candidate_supersedes() {
    let (result, requests, history, tools) = run_scripted(
        vec![
            "candidate one",
            "candidate two",
            "candidate three",
            "candidate four",
        ],
        vec![
            Some("nudge one"),
            Some("nudge two"),
            Some("nudge three"),
            None,
        ],
        4,
    )
    .await;
    let committed = result.expect("turn committed");
    assert_eq!(committed.response, "candidate four");
    assert_eq!(requests.lock().unwrap().len(), 4);
    assert_eq!(*tools.attempts.lock().unwrap(), vec![0, 1, 2]);
    let history = history.lock().unwrap().clone();
    assert_eq!(history.len(), 2);
    assert!(
        matches!(&history[1], Message::Assistant { content, .. } if content == "candidate four")
    );
}
