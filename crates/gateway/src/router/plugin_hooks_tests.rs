use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::*;
use crate::platform::{PlatformCapabilities, SendResult};
use crate::settings::GatewaySettings;

#[derive(Default)]
struct StubPlatform {
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Platform for StubPlatform {
    fn id(&self) -> PlatformId {
        PlatformId::new("telegram")
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::default()
    }
    async fn connect(&self) -> Result<bool> {
        Ok(true)
    }
    async fn disconnect(&self) -> Result<()> {
        Ok(())
    }
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _: Option<&Value>,
    ) -> SendResult {
        self.sent
            .lock()
            .unwrap()
            .push((chat_id.to_owned(), content.to_owned()));
        SendResult::ok(Some("1".into()))
    }
}

type HookHandler = dyn Fn(&str, &Value) -> Vec<Value> + Send + Sync;

#[derive(Default)]
struct HookRunner {
    seen: Mutex<Vec<String>>,
    hooks: Mutex<Vec<(String, Value)>>,
    handler: Option<Box<HookHandler>>,
}

impl HookRunner {
    fn with_handler(handler: impl Fn(&str, &Value) -> Vec<Value> + Send + Sync + 'static) -> Self {
        Self {
            handler: Some(Box::new(handler)),
            ..Self::default()
        }
    }

    fn hook_calls(&self, name: &str) -> Vec<Value> {
        self.hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|(hook, _)| hook == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }
}

#[async_trait]
impl TurnRunner for HookRunner {
    async fn run(&self, request: TurnRequest) -> Result<String> {
        self.seen.lock().unwrap().push(request.text.clone());
        Ok(format!("echo: {}", request.text))
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hooks
            .lock()
            .unwrap()
            .push((name.to_owned(), payload.clone()));
        match &self.handler {
            Some(handler) => handler(name, &payload),
            None => Vec::new(),
        }
    }
}

struct Harness {
    _dir: tempfile::TempDir,
    router: Arc<GatewayRouter>,
    platform: Arc<StubPlatform>,
    runner: Arc<HookRunner>,
}

fn harness(runner: HookRunner) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let pairing = PairingStore::open(dir.path(), None).unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    let runner = Arc::new(runner);
    let platform = Arc::new(StubPlatform::default());
    let vars: HashMap<String, String> = [("TELEGRAM_ALLOWED_USERS", "1")]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let mut router = GatewayRouter::new(
        GatewaySettings::default(),
        None,
        Some(pairing),
        routes,
        runner.clone(),
        Arc::new(move |name| vars.get(name).cloned()),
    );
    let names = AuthzNames {
        allowlist_suppresses_pairing: true,
        ..AuthzNames::for_platform("telegram")
    };
    router.add_platform(platform.clone(), names);
    Harness {
        _dir: dir,
        router: Arc::new(router),
        platform,
        runner,
    }
}

fn dm(user: &str, text: &str) -> MessageEvent {
    let mut source = SessionSource::new(PlatformId::new("telegram"), user);
    source.user_id = Some(user.to_owned());
    let mut event = MessageEvent::text(source, text);
    event.message_id = Some(format!("m-{text}"));
    event
}

#[tokio::test]
async fn gateway_platform_event_is_authorized_and_dispatched() {
    let h = harness(HookRunner::default());
    let mut source = SessionSource::new(PlatformId::new("telegram"), "1");
    source.user_id = Some("1".to_owned());
    let event = json!({
        "platform": "telegram",
        "event_type": "reaction",
        "payload": {"emojis": ["👍"], "chat_id": "1", "message_id": "9"},
    });
    assert!(
        h.router
            .handle_platform_event(event.clone(), source.clone())
            .await
    );
    let calls = h.runner.hook_calls("gateway_platform_event");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["platform"], "telegram");
    assert_eq!(calls[0]["event_type"], "reaction");
    assert_eq!(calls[0]["payload"]["emojis"][0], "👍");

    let mut denied = source.clone();
    denied.user_id = Some("2".to_owned());
    assert!(!h.router.handle_platform_event(event, denied).await);
    assert_eq!(h.runner.hook_calls("gateway_platform_event").len(), 1);
}

#[tokio::test]
async fn gateway_pre_dispatch_rewrites_and_skips_before_admission() {
    let h = harness(HookRunner::with_handler(|name, payload| match name {
        "pre_gateway_dispatch" => match payload["text"].as_str() {
            Some("rewrite me") => vec![json!({"action": "rewrite", "text": "rewritten"})],
            Some("skip me") => vec![json!({"action": "skip", "reason": "plugin says no"})],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }));
    h.router.handle(dm("1", "rewrite me")).await;
    h.router.wait_idle().await;
    assert_eq!(*h.runner.seen.lock().unwrap(), vec!["rewritten".to_owned()]);
    assert_eq!(
        h.platform.sent.lock().unwrap().as_slice(),
        &[("1".to_owned(), "echo: rewritten".to_owned())]
    );
    let dispatch = h.runner.hook_calls("pre_gateway_dispatch");
    assert_eq!(dispatch.len(), 1);
    assert_eq!(dispatch[0]["platform"], "telegram");
    assert_eq!(dispatch[0]["text"], "rewrite me");
    assert_eq!(dispatch[0]["event"]["text"], "rewrite me");

    h.router.handle(dm("1", "skip me")).await;
    h.router.wait_idle().await;
    assert_eq!(h.runner.seen.lock().unwrap().len(), 1);
    assert_eq!(h.platform.sent.lock().unwrap().len(), 1);
    assert_eq!(h.runner.hook_calls("pre_gateway_dispatch").len(), 2);
}

#[tokio::test]
async fn gateway_post_admission_handles_message_before_any_turn() {
    let h = harness(HookRunner::with_handler(|name, payload| match name {
        "post_gateway_admission" if payload["text"] == "handled" => {
            vec![json!({"action": "handled", "reply": "handled reply"})]
        }
        _ => Vec::new(),
    }));
    h.router.handle(dm("1", "handled")).await;
    h.router.wait_idle().await;
    assert!(h.runner.seen.lock().unwrap().is_empty());
    assert_eq!(
        h.platform.sent.lock().unwrap().as_slice(),
        &[("1".to_owned(), "handled reply".to_owned())]
    );
    let calls = h.runner.hook_calls("post_gateway_admission");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["platform"], "telegram");
    assert_eq!(calls[0]["message_id"], "m-handled");
    assert_eq!(calls[0]["session_key"], "agent:main:telegram:dm:1");
    assert!(calls[0]["session_id"].as_str().is_some());
}

#[tokio::test]
async fn gateway_pre_command_and_session_reset_hooks_fire_with_payloads() {
    let h = harness(HookRunner::with_handler(|name, _payload| match name {
        "on_session_finalize" => vec![json!({"message": "bye"})],
        _ => Vec::new(),
    }));
    h.router.handle(dm("1", "/status")).await;
    h.router.handle(dm("1", "/stop")).await;
    let commands = h.runner.hook_calls("pre_command");
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0]["surface"], "gateway");
    assert_eq!(commands[0]["command"], "status");
    assert_eq!(commands[0]["alias_used"], "status");
    assert_eq!(commands[0]["platform"], "telegram");
    assert!(h.runner.hook_calls("agent_loop_stopped").is_empty());

    h.router.handle(dm("1", "first message")).await;
    h.router.wait_idle().await;
    let old_id = h
        .router
        .routes
        .get("agent:main:telegram:dm:1")
        .expect("route session");
    h.router.handle(dm("1", "/new")).await;
    h.router.wait_idle().await;
    let finalize = h.runner.hook_calls("on_session_finalize");
    assert_eq!(finalize.len(), 1, "{finalize:?}");
    assert_eq!(finalize[0]["session_id"], old_id.as_str());
    assert_eq!(finalize[0]["reason"], "new_session");
    let reset = h.runner.hook_calls("on_session_reset");
    assert_eq!(reset.len(), 1, "{reset:?}");
    assert_eq!(reset[0]["old_session_id"], old_id.as_str());
    assert_eq!(reset[0]["reason"], "new_session");
    assert_eq!(reset[0]["platform"], "telegram");
    let new_id = h.router.routes.get("agent:main:telegram:dm:1").unwrap();
    assert_eq!(reset[0]["new_session_id"], new_id.as_str());
    assert_eq!(reset[0]["session_id"], new_id.as_str());
}
