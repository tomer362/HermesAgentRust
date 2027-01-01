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

fn boot_with_messages(messages: Value, reasoning_full: Option<bool>) -> App {
    let mut app = App::with_options(hermes_tui::AppOptions::interactive());
    let effects = app.on_connected(1_000);
    if let Some(full) = reasoning_full {
        let get_reasoning = effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Request {
                    tag: tag @ RequestTag::ConfigGetReasoning,
                    ..
                } => Some(tag.clone()),
                _ => None,
            })
            .expect("config.get reasoning effect");
        app.on_response(
            get_reasoning,
            Ok(json!({
                "key": "reasoning",
                "value": "",
                "display": "show",
                "reasoning_full": full
            })),
        );
    }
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
            "message_count": messages.as_array().map_or(0, Vec::len),
            "messages": messages,
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"}
        })),
    );
    app
}

fn long_reasoning_messages() -> Value {
    let lines: Vec<String> = (1..=12).map(|n| format!("thought line {n}")).collect();
    json!([
        {"role": "user", "text": "Question"},
        {
            "role": "assistant",
            "text": "Answer.",
            "reasoning": lines.join("\n")
        }
    ])
}

#[test]
fn stored_history_reasoning_is_projected_and_clamped_to_ten_lines() {
    let app = boot_with_messages(long_reasoning_messages(), Some(false));
    let rendered = render_app_to_string(&app, 100, 80);
    assert!(rendered.contains("thinking › thought line 1"), "{rendered}");
    assert!(rendered.contains("thought line 10"), "{rendered}");
    assert!(!rendered.contains("thought line 11"), "{rendered}");
    assert!(
        rendered.contains("2 more lines — /reasoning full to show"),
        "{rendered}"
    );
    assert!(rendered.contains("Answer."), "{rendered}");
}

#[test]
fn persisted_reasoning_full_config_shows_every_stored_line() {
    let app = boot_with_messages(long_reasoning_messages(), Some(true));
    let rendered = render_app_to_string(&app, 100, 120);
    assert!(rendered.contains("thought line 12"), "{rendered}");
    assert!(!rendered.contains("more lines"), "{rendered}");
}

#[test]
fn reasoning_slash_full_and_clamp_update_the_transcript_clamp() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = boot_with_messages(long_reasoning_messages(), Some(false));
    app.set_input("/reasoning full");
    let effects = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigSetReasoning { .. },
                method,
                params,
                ..
            } if method == "config.set" && params["value"] == "full" => Some(tag.clone()),
            _ => None,
        })
        .expect("config.set reasoning full effect");
    app.on_response(tag, Ok(json!({"key": "reasoning", "value": "full"})));
    let rendered = render_app_to_string(&app, 100, 120);
    assert!(rendered.contains("thought line 12"), "{rendered}");
    assert!(!rendered.contains("more lines"), "{rendered}");

    app.set_input("/reasoning clamp");
    let effects = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ConfigSetReasoning { .. },
                method,
                params,
                ..
            } if method == "config.set" && params["value"] == "clamp" => Some(tag.clone()),
            _ => None,
        })
        .expect("config.set reasoning clamp effect");
    app.on_response(tag, Ok(json!({"key": "reasoning", "value": "clamp"})));
    let rendered = render_app_to_string(&app, 100, 80);
    assert!(!rendered.contains("thought line 11"), "{rendered}");
    assert!(
        rendered.contains("2 more lines — /reasoning full to show"),
        "{rendered}"
    );
}
