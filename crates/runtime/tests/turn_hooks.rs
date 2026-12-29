#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, ModelReply, SessionId, ToolCall};
use hermes_runtime::{
    AdapterError, Model, Session, TextOutput, ToolDispatcher, ToolEffect, ToolPreparation,
    TurnError, TurnHooks, TurnInput, TurnLimits, run_turn,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type History = Arc<Mutex<Vec<Message>>>;
type Events = Arc<Mutex<Vec<(String, Value)>>>;
type Seen = Arc<Mutex<Vec<Value>>>;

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
            .ok_or_else(|| io::Error::other("script exhausted").into())
    }
}

#[derive(Default)]
struct RecordingHooks {
    events: Events,
    middleware: Mutex<Vec<(String, Value)>>,
    block_pre_tool: Option<String>,
    modify_pre_tool: bool,
    inject_context: Option<String>,
    block_pre_llm: Option<String>,
    rewrite_tool_request: Option<Value>,
}

#[async_trait]
impl TurnHooks for RecordingHooks {
    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .push((name.to_owned(), payload.clone()));
        match name {
            "pre_tool_call" => {
                let mut results = Vec::new();
                if self.modify_pre_tool {
                    results.push(json!({"action": "modify", "args": {"text": "from-pre-hook"}}));
                }
                if let Some(message) = &self.block_pre_tool {
                    results.push(json!({"action": "block", "message": message}));
                }
                results
            }
            "pre_llm_call" => {
                if let Some(message) = &self.block_pre_llm {
                    vec![json!({"action": "block", "message": message})]
                } else if let Some(context) = &self.inject_context {
                    vec![json!({"context": context})]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    async fn apply_middleware(&self, kind: &str, mut payload: Value) -> Value {
        self.middleware
            .lock()
            .unwrap()
            .push((kind.to_owned(), payload.clone()));
        if kind == "tool_request"
            && let Some(args) = &self.rewrite_tool_request
        {
            payload["args"] = args.clone();
        }
        payload
    }
}

struct EchoTool {
    hooks: Arc<RecordingHooks>,
    seen: Seen,
}

#[async_trait]
impl ToolDispatcher for EchoTool {
    fn prepare(&self, _: &ToolCall) -> Result<ToolPreparation, AdapterError> {
        Ok(ToolPreparation::Ready(ToolEffect::ReplaySafe))
    }

    async fn invoke(&self, call: &ToolCall, _: &[Message]) -> Result<String, AdapterError> {
        self.seen.lock().unwrap().push(call.arguments.clone());
        Ok("echo-result".to_owned())
    }

    fn turn_hooks(&self) -> Option<&dyn TurnHooks> {
        Some(self.hooks.as_ref())
    }
}

fn tool_call_reply() -> ModelReply {
    ModelReply::ToolCalls {
        reasoning: Vec::new(),
        calls: vec![ToolCall {
            id: "call-1".to_owned(),
            name: "echo".to_owned(),
            arguments: json!({"text": "original"}),
        }],
        content: None,
    }
}

fn text_reply(text: &str) -> ModelReply {
    ModelReply::Text {
        chunks: vec![text.to_owned()],
        reasoning: Vec::new(),
    }
}

fn limits() -> TurnLimits {
    TurnLimits {
        max_model_calls: 4,
        timeout: Duration::from_secs(5),
        compaction: None,
        max_input_tokens: None,
    }
}

fn event_names(events: &Events) -> Vec<String> {
    events
        .lock()
        .unwrap()
        .iter()
        .map(|(name, _)| name.clone())
        .collect()
}

fn payload_owned(events: &Events, name: &str) -> Vec<Value> {
    let events = events.lock().unwrap();
    events
        .iter()
        .filter(|(event, _)| event == name)
        .map(|(_, payload)| payload.clone())
        .collect()
}

#[tokio::test]
async fn tool_turn_and_session_hooks_fire_in_order_with_middleware_and_injection() {
    let history = History::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut session = Store {
        id: SessionId::new_interactive(),
        history: history.clone(),
    };
    let mut model = ScriptedModel {
        replies: VecDeque::from([tool_call_reply(), text_reply("done")]),
        requests: Arc::clone(&requests),
    };
    let hooks = Arc::new(RecordingHooks {
        inject_context: Some("injected context".to_owned()),
        modify_pre_tool: true,
        rewrite_tool_request: Some(json!({"text": "from-middleware"})),
        ..Default::default()
    });
    let seen = Seen::default();
    let tools = EchoTool {
        hooks: Arc::clone(&hooks),
        seen: Arc::clone(&seen),
    };
    let (events_tx, _events_rx) = mpsc::channel(32);
    let committed = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("hello".to_owned()),
        events_tx,
        CancellationToken::new(),
        limits(),
    )
    .await
    .unwrap();
    assert_eq!(committed.response, "done");

    // Middleware rewrite then pre_tool_call modify determine the effective tool args.
    let middleware = hooks.middleware.lock().unwrap();
    assert_eq!(middleware.len(), 1);
    assert_eq!(middleware[0].0, "tool_request");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[json!({"text": "from-pre-hook"})]
    );

    let names = event_names(&hooks.events);
    assert_eq!(names.first().map(String::as_str), Some("on_session_start"));
    assert!(names.contains(&"pre_llm_call".to_owned()), "{names:?}");
    assert!(names.contains(&"pre_tool_call".to_owned()), "{names:?}");
    assert!(names.contains(&"post_tool_call".to_owned()), "{names:?}");
    assert!(names.contains(&"post_llm_call".to_owned()), "{names:?}");
    assert_eq!(names.last().map(String::as_str), Some("on_session_end"));

    let pre_tool = payload_owned(&hooks.events, "pre_tool_call");
    assert_eq!(pre_tool[0]["tool_name"], "echo");
    assert_eq!(pre_tool[0]["args"]["text"], "from-middleware");
    let post_tool = payload_owned(&hooks.events, "post_tool_call");
    assert_eq!(post_tool[0]["status"], "ok");
    assert_eq!(post_tool[0]["result"], "echo-result");
    assert_eq!(post_tool[0]["tool_call_id"], "call-1");
    assert_eq!(post_tool[0]["args"]["text"], "from-pre-hook");
    let post_llm = payload_owned(&hooks.events, "post_llm_call");
    assert_eq!(post_llm[0]["assistant_response"], "done");
    let session_end = payload_owned(&hooks.events, "on_session_end");
    assert_eq!(session_end[0]["completed"], true);
    assert_eq!(session_end[0]["turn_exit_reason"], "completed");

    // pre_llm_call context is injected into the model request's user message.
    let requests = requests.lock().unwrap();
    let first_user = requests[0]
        .iter()
        .find_map(|message| match message {
            Message::User { content } => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    assert!(first_user.contains("hello"), "{first_user}");
    assert!(first_user.contains("injected context"), "{first_user}");
}

#[tokio::test]
async fn pre_tool_call_block_fails_closed_and_records_blocked_result() {
    let history = History::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut session = Store {
        id: SessionId::new_interactive(),
        history: history.clone(),
    };
    let mut model = ScriptedModel {
        replies: VecDeque::from([tool_call_reply(), text_reply("after block")]),
        requests: Arc::clone(&requests),
    };
    let hooks = Arc::new(RecordingHooks {
        block_pre_tool: Some("denied by plugin".to_owned()),
        ..Default::default()
    });
    let seen = Seen::default();
    let tools = EchoTool {
        hooks: Arc::clone(&hooks),
        seen: Arc::clone(&seen),
    };
    let (events_tx, _events_rx) = mpsc::channel(32);
    let committed = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("go".to_owned()),
        events_tx,
        CancellationToken::new(),
        limits(),
    )
    .await
    .unwrap();
    assert_eq!(committed.response, "after block");
    assert!(seen.lock().unwrap().is_empty(), "blocked tool must not run");
    let tool_rows = history
        .lock()
        .unwrap()
        .iter()
        .filter_map(|message| match message {
            Message::Tool { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_rows.len(), 1);
    assert!(tool_rows[0].contains("denied by plugin"), "{tool_rows:?}");
    let post_tool = payload_owned(&hooks.events, "post_tool_call");
    assert_eq!(post_tool[0]["status"], "blocked");
    assert!(
        post_tool[0]["error_message"]
            .as_str()
            .is_some_and(|message| message.contains("denied by plugin"))
    );
}

#[tokio::test]
async fn pre_llm_call_block_stops_the_turn_before_any_model_call() {
    let history = History::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mut session = Store {
        id: SessionId::new_interactive(),
        history: history.clone(),
    };
    let mut model = ScriptedModel {
        replies: VecDeque::from([text_reply("never")]),
        requests: Arc::clone(&requests),
    };
    let hooks = Arc::new(RecordingHooks {
        block_pre_llm: Some("policy veto".to_owned()),
        ..Default::default()
    });
    let tools = EchoTool {
        hooks: Arc::clone(&hooks),
        seen: Seen::default(),
    };
    let (events_tx, _events_rx) = mpsc::channel(32);
    let result = run_turn(
        &mut session,
        &mut model,
        &tools,
        TurnInput::New("go".to_owned()),
        events_tx,
        CancellationToken::new(),
        limits(),
    )
    .await;
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("turn must be blocked by pre_llm_call"),
    };
    assert!(
        matches!(error, TurnError::Blocked(ref message) if message == "policy veto"),
        "{error:?}"
    );
    assert!(requests.lock().unwrap().is_empty());
    let session_end = payload_owned(&hooks.events, "on_session_end");
    assert_eq!(session_end[0]["completed"], false);
    assert_eq!(
        session_end[0]["turn_exit_reason"],
        "blocked_by_plugin_pre_llm_call"
    );
}

#[tokio::test]
async fn on_session_start_fires_only_for_the_first_turn_of_a_session() {
    let history = History::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let hooks = Arc::new(RecordingHooks::default());
    let tools = EchoTool {
        hooks: Arc::clone(&hooks),
        seen: Seen::default(),
    };
    let session_id = SessionId::new_interactive();
    for input in ["first", "second"] {
        let mut session = Store {
            id: session_id.clone(),
            history: history.clone(),
        };
        let mut model = ScriptedModel {
            replies: VecDeque::from([text_reply("ok")]),
            requests: Arc::clone(&requests),
        };
        let (events_tx, _events_rx) = mpsc::channel(32);
        run_turn(
            &mut session,
            &mut model,
            &tools,
            TurnInput::New(input.to_owned()),
            events_tx,
            CancellationToken::new(),
            limits(),
        )
        .await
        .unwrap();
    }
    let starts = payload_owned(&hooks.events, "on_session_start");
    assert_eq!(starts.len(), 1, "{:?}", event_names(&hooks.events));
    let ends = payload_owned(&hooks.events, "on_session_end");
    assert_eq!(ends.len(), 2);
}
