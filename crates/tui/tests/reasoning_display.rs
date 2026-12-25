#![forbid(unsafe_code)]

use hermes_tui::app::{App, Effect, RequestTag};
use hermes_tui::ui::render_app_to_string;
use serde_json::{Value, json};

fn event(kind: &str, session_id: &str, seq: u64, payload: Value) -> Value {
    json!({"type": kind, "session_id": session_id, "seq": seq, "payload": payload})
}

fn boot_app() -> App {
    let mut app = App::with_options(hermes_tui::AppOptions::interactive());
    let effects = app.on_connected(1_000);
    let create_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::CreateSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .expect("create effect");
    app.on_response(
        RequestTag::ClientCapabilities,
        Ok(json!({"server_requests": [], "client_activity": false})),
    );
    app.on_response(
        create_tag,
        Ok(json!({
            "session_id": "sess-1234567890abcdef",
            "stored_session_id": "sess-1234567890abcdef",
            "message_count": 0,
            "messages": [],
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"}
        })),
    );
    app
}

#[test]
fn reasoning_delta_renders_live_and_survives_completion() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    app.on_event_params(&event(
        "reasoning.delta",
        sid,
        2,
        json!({"text": "plan the fix"}),
    ));
    app.on_event_params(&event("message.delta", sid, 3, json!({"text": "Answer."})));
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("thinking › plan the fix"), "{rendered}");
    assert!(rendered.contains("Answer."), "{rendered}");
    app.on_event_params(&event(
        "message.complete",
        sid,
        4,
        json!({"text": "Answer.", "status": "complete"}),
    ));
    assert!(app.streaming.is_none());
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("plan the fix"), "{rendered}");
    assert!(rendered.contains("Answer."), "{rendered}");
    let assistant = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .unwrap();
    assert_eq!(assistant.text, "Answer.");
}
