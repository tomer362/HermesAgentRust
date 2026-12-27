use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hermes_rpc::{RpcError, error_frame};
use hermes_tui::app::{
    App, ConnectionState, Effect, RECOVERY_LIMIT, RECOVERY_WINDOW_MS, RequestTag,
    plan_gateway_recovery, reconnect_delay_ms,
};
use hermes_tui::ui::render_app_to_string;
use serde_json::{Value, json};

fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, modifiers)
}

fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        if ch == '\n' {
            app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        } else {
            app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }
}

fn event(kind: &str, session_id: &str, seq: u64, payload: Value) -> Value {
    json!({
        "type": kind,
        "session_id": session_id,
        "seq": seq,
        "payload": payload,
    })
}

fn boot_app() -> App {
    boot_app_with(hermes_tui::AppOptions::interactive())
}

fn boot_app_with(options: hermes_tui::AppOptions) -> App {
    let mut app = App::with_options(options);
    let effects = app.on_connected(1_000);
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ClientCapabilities,
            method,
            ..
        }) if method == "client.capabilities"
    ));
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
            "info": {
                "model": "fake-model",
                "provider": "fixture",
                "cwd": "/tmp/project",
                "title": "Test Chat",
                "running": false,
            }
        })),
    );
    app
}

fn submit_effect(effects: &[Effect]) -> (RequestTag, Value) {
    effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag,
                method,
                params,
            } if method == "prompt.submit" => Some((tag.clone(), params.clone())),
            _ => None,
        })
        .expect("prompt.submit effect")
}

#[test]
fn multi_line_input_submits_busy_queues_and_streams_tools() {
    let mut app = boot_app();
    type_text(&mut app, "line one");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut app, "line two");
    assert_eq!(app.input, "line one\nline two");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, params) = submit_effect(&effects);
    assert_eq!(params["text"], "line one\nline two");
    assert_eq!(params["session_id"], "sess-1234567890abcdef");
    assert!(app.input.is_empty());
    assert_eq!(app.transcript.last().unwrap().role, hermes_tui::Role::User);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    assert!(app.running);

    type_text(&mut app, "queued follow up");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert_eq!(app.queued.len(), 1);
    assert!(render_app_to_string(&app, 80, 20).contains("1 queued"));

    let sid = "sess-1234567890abcdef";
    assert!(
        app.on_event_params(&event("message.start", sid, 1, json!({})))
            .is_empty()
    );
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "Hel"})));
    app.on_event_params(&event(
        "tool.start",
        sid,
        3,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));
    app.on_event_params(&event(
        "tool.complete",
        sid,
        4,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));
    app.on_event_params(&event("message.delta", sid, 5, json!({"text": "lo"})));
    assert_eq!(app.streaming.as_ref().unwrap().text, "Hello");
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("read_file"), "{rendered}");
    assert!(rendered.contains("Hello"), "{rendered}");

    let effects = app.on_event_params(&event(
        "message.complete",
        sid,
        6,
        json!({
            "text": "Hello",
            "status": "complete",
            "response_previewed": true,
            "usage": {"model": "fake-model", "input": 3, "output": 2, "total": 42, "calls": 1}
        }),
    ));
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert_eq!(app.usage.as_ref().unwrap().total, 42);
    let assistant = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .expect("assistant transcript entry");
    assert_eq!(assistant.text, "Hello");
    assert_eq!(assistant.tools.len(), 1);
    assert_eq!(assistant.tools[0].name, "read_file");

    // Queued follow-up drains after completion.
    let effects = app.on_response(
        effects
            .into_iter()
            .find_map(|effect| match effect {
                Effect::Request { tag, .. } => Some(tag),
                _ => None,
            })
            .expect("queued submit tag"),
        Ok(json!({"status": "streaming"})),
    );
    assert!(effects.is_empty());
    assert_eq!(app.transcript.last().unwrap().text, "queued follow up");

    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("Hello"), "{rendered}");
    assert!(rendered.contains("42 tok"), "{rendered}");
    assert!(rendered.contains("fake-model"), "{rendered}");
    assert!(rendered.contains("Test Chat"), "{rendered}");
}

#[test]
fn duplicate_and_stale_events_are_ignored() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "a"})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "a"})));
    app.on_event_params(&event("message.delta", sid, 1, json!({"text": "old"})));
    app.on_event_params(&event(
        "message.delta",
        "other-session",
        3,
        json!({"text": "x"}),
    ));
    assert_eq!(app.streaming.as_ref().unwrap().text, "a");
    assert_eq!(app.last_seq, 2);
}

#[test]
fn slash_palette_and_commands_cover_list_resume_new_status_and_fallback() {
    let mut app = boot_app();
    type_text(&mut app, "/resu");
    let matches = app.palette_matches();
    assert!(matches.iter().any(|command| command.name == "resume"));
    assert_eq!(matches.len(), 1);
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("/resume"), "{rendered}");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input, "/resume ");
    app.set_input("/resume");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ListSessions,
                method,
                ..
            } if method == "session.list" => Some(tag.clone()),
            _ => None,
        })
        .expect("session.list effect");
    app.on_response(
        tag,
        Ok(json!({"sessions": [
            {"id": "old-session-1234567890", "title": "Old One", "preview": "hi there", "message_count": 4},
            {"id": "newer-session-abcdef", "title": "Newer", "preview": "latest", "message_count": 2}
        ]})),
    );
    assert!(app.overlay.is_some());
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("Old One"), "{rendered}");
    assert!(rendered.contains("Newer"), "{rendered}");
    assert!(rendered.contains("quick pick"), "{rendered}");
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                params,
            } if method == "session.resume" => {
                assert_eq!(params["session_id"], "newer-session-abcdef");
                assert_eq!(target, "newer-session-abcdef");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("resume effect");
    assert!(app.overlay.is_none());
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": "newer-session-abcdef",
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "hello"},
                {"role": "assistant", "text": "world"}
            ],
            "info": {"model": "m2", "provider": "p2", "title": "Newer", "cwd": "/tmp"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::SyncEvents { apply: false, .. }, method, .. }
            if method == "session.events.since"
    )));
    assert_eq!(app.session_id.as_deref(), Some("newer-session-abcdef"));
    let rendered = render_app_to_string(&app, 80, 24);
    assert!(rendered.contains("hello"), "{rendered}");
    assert!(rendered.contains("world"), "{rendered}");
    assert!(rendered.contains("m2"), "{rendered}");

    // /new closes the idle session and creates a titled replacement.
    app.set_input("/new demo title");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.close"
    )));
    let create_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::CreateSession { title, .. },
                method,
                params,
            } if method == "session.create" => {
                assert_eq!(title.as_deref(), Some("demo title"));
                assert_eq!(params["title"], "demo title");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("create effect");
    app.on_response(
        create_tag,
        Ok(json!({
            "session_id": "third-session-000000000",
            "message_count": 0,
            "messages": [],
            "info": {"model": "m3", "provider": "p3", "title": "demo title", "cwd": "/tmp"}
        })),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Started session"))
    );
    assert_eq!(app.session_id.as_deref(), Some("third-session-000000000"));

    // /status forwards the gateway's bounded status text.
    app.set_input("/status");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let status_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SessionStatus { .. },
                method,
                ..
            } if method == "session.status" => Some(tag.clone()),
            _ => None,
        })
        .expect("status effect");
    app.on_response(
        status_tag,
        Ok(json!({"output": "Session: third\nStatus: idle\n"})),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Status: idle"))
    );

    // Unknown slash commands fall through to slash.exec and surface -32601.
    app.set_input("/model gpt");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                params,
            } if method == "slash.exec" => {
                assert_eq!(command, "model gpt");
                assert_eq!(params["command"], "model gpt");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("slash.exec effect");
    app.on_response(
        slash_tag,
        Err(RpcError::new(-32601, "unknown method: slash.exec")),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("slash.exec"))
    );

    // !cmd falls through to shell.exec (also unported).
    app.set_input("!ls -la");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ShellExec { command, .. }, method, .. }
            if method == "shell.exec" && command == "ls -la"
    )));
}

#[test]
fn picker_quick_pick_new_and_cancel_keys() {
    let mut app = boot_app();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: vec![
            hermes_tui::protocol::SessionRow {
                id: "one-111111111111".to_owned(),
                title: "One".to_owned(),
                preview: "first".to_owned(),
                ..Default::default()
            },
            hermes_tui::protocol::SessionRow {
                id: "two-222222222222".to_owned(),
                title: "Two".to_owned(),
                preview: "second".to_owned(),
                ..Default::default()
            },
        ],
        selected: 0,
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request { tag: RequestTag::ResumeSession { target, .. }, method, .. })
            if method == "session.resume" && target == "two-222222222222"
    ));
    assert!(app.overlay.is_none());

    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('n'), KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.create"
    )));

    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
}

#[test]
fn approval_prompts_answer_deny_quick_pick_and_render() {
    let mut app = boot_app();
    let effects = app.on_server_request(
        json!("srq-approval-1"),
        "approval",
        &json!({
            "session_id": "sess-1234567890abcdef",
            "description": "Run a dangerous command",
            "command": "rm -rf /tmp/example",
            "allow_permanent": true
        }),
    );
    assert!(effects.is_empty());
    assert!(app.visible_prompt().is_some());
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("rm -rf /tmp/example"), "{rendered}");
    assert!(rendered.contains("Allow once"), "{rendered}");
    assert!(rendered.contains("Always allow"), "{rendered}");
    assert!(rendered.contains("Deny"), "{rendered}");
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-1"),
            result: json!({"choice": "session"}),
        }]
    );
    assert!(app.prompts.is_empty());

    // Esc denies; quick-pick letter works too.
    app.on_server_request(
        json!("srq-approval-2"),
        "approval",
        &json!({"command": "echo hi"}),
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-2"),
            result: json!({"choice": "deny"}),
        }]
    );
    app.on_server_request(
        json!("srq-approval-3"),
        "approval",
        &json!({"command": "echo hi", "allow_permanent": false, "smart_denied": true}),
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(!rendered.contains("Always allow"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-approval-3"),
            result: json!({"choice": "once"}),
        }]
    );
}

#[test]
fn clarify_prompts_batch_answers_cancel_and_prefill() {
    let mut app = boot_app();
    let params = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [
            {"qid": "q1", "question": "Pick a color", "choices": ["red", "blue"]},
            {"qid": "q2", "question": "Why?"}
        ]
    });
    assert!(
        app.on_server_request(json!("srq-clarify-1"), "clarify", &params)
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Pick a color"), "{rendered}");
    assert!(rendered.contains("red"), "{rendered}");
    // Quick-pick second choice, then type a free-text answer for question 2.
    assert!(
        app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE))
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Why?"), "{rendered}");
    assert!(rendered.contains("Clarify 2/2"), "{rendered}");
    type_text(&mut app, "because");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-1"),
            result: json!({
                "answers": {"q1": "blue", "q2": "because"},
                "outcome": "submitted"
            }),
        }]
    );

    // Esc cancels all remaining questions.
    assert!(
        app.on_server_request(json!("srq-clarify-2"), "clarify", &params)
            .is_empty()
    );
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-2"),
            result: json!({"answers": null, "outcome": "cancelled"}),
        }]
    );

    // Reconnect replay with a locked answer resumes on the first unanswered question.
    let replay = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [
            {"qid": "q1", "question": "Pick a color", "choices": ["red", "blue"]},
            {"qid": "q2", "question": "Why?"}
        ],
        "answers": {"q1": "red"}
    });
    assert!(
        app.on_server_request(json!("srq-clarify-3"), "clarify", &replay)
            .is_empty()
    );
    type_text(&mut app, "because");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Respond { result, .. }]
            if result["answers"]["q1"] == "red" && result["answers"]["q2"] == "because"
    ));

    // Empty question list answers immediately with {}.
    let effects = app.on_server_request(
        json!("srq-clarify-4"),
        "clarify",
        &json!({"session_id": "sess-1234567890abcdef", "questions": []}),
    );
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-clarify-4"),
            result: json!({}),
        }]
    );
}

#[test]
fn mcp_elicitation_clarify_card_answers_and_mcp_progress_updates_the_notice() {
    let mut app = boot_app();
    let params = json!({
        "session_id": "sess-1234567890abcdef",
        "questions": [{
            "qid": "q0",
            "question": "fake asks: Approve access? token=[REDACTED] (required)",
            "choices": ["Yes", "No"],
            "multi_select": false
        }]
    });
    assert!(
        app.on_server_request(json!("srq-mcp-elicit"), "clarify", &params)
            .is_empty()
    );
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Approve access"), "{rendered}");
    assert!(rendered.contains("Yes"), "{rendered}");
    assert!(rendered.contains("No"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('1'), KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-mcp-elicit"),
            result: json!({
                "answers": {"q0": "Yes"},
                "outcome": "submitted"
            }),
        }]
    );
    assert!(
        app.on_event_params(&event(
            "mcp.progress",
            "sess-1234567890abcdef",
            5,
            json!({"progress": 1, "total": 2, "message": "stage one"})
        ))
        .is_empty()
    );
    assert_eq!(app.notice.as_deref(), Some("MCP: stage one"));
}

#[test]
fn masked_value_prompts_do_not_render_secret_and_unsupported_requests_decline() {
    let mut app = boot_app();
    assert!(
        app.on_server_request(
            json!("srq-sudo"),
            "sudo",
            &json!({"session_id": "sess-1234567890abcdef", "command": "apt install thing"})
        )
        .is_empty()
    );
    type_text(&mut app, "hunter2");
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert!(rendered.contains("•"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-sudo"),
            result: json!({"value": "hunter2"}),
        }]
    );

    assert!(app.on_server_request(
        json!("srq-secret"),
        "secret",
        &json!({"session_id": "sess-1234567890abcdef", "env_var": "API_KEY", "prompt": "Paste API key"})
    ).is_empty());
    let rendered = render_app_to_string(&app, 80, 28);
    assert!(rendered.contains("Paste API key"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        effects,
        vec![Effect::Respond {
            id: json!("srq-secret"),
            result: json!({"value": ""}),
        }]
    );

    let effects = app.on_server_request(
        json!("srq-preview"),
        "preview.read",
        &json!({"session_id": "sess-1234567890abcdef"}),
    );
    assert_eq!(
        effects,
        vec![Effect::RespondError {
            id: json!("srq-preview"),
            code: -32601,
            message: hermes_rpc::unknown_method_message("preview.read"),
        }]
    );

    // A prompt for another session is deferred until that session is active.
    assert!(
        app.on_server_request(
            json!("srq-other"),
            "approval",
            &json!({"session_id": "other-session", "command": "echo other"})
        )
        .is_empty()
    );
    assert!(app.visible_prompt().is_none());
    assert_eq!(app.prompts.len(), 1);
    // request.cancel withdraws it.
    app.on_event_params(&event(
        "request.cancel",
        "other-session",
        1,
        json!({"id": "srq-other", "method": "approval", "reason": "interrupted"}),
    ));
    assert!(app.prompts.is_empty());
}

#[test]
fn recovery_plan_budget_matches_upstream() {
    let none = plan_gateway_recovery(None, None, &[], 1_000);
    assert!(!none.recover);
    assert!(none.session_id.is_none());

    let first = plan_gateway_recovery(Some("s1"), None, &[], 1_000);
    assert!(first.recover);
    assert_eq!(first.attempts, vec![1_000]);
    assert_eq!(first.session_id.as_deref(), Some("s1"));

    let second = plan_gateway_recovery(None, Some("s1"), &first.attempts, 2_000);
    assert!(second.recover);
    assert_eq!(second.attempts.len(), 2);
    let third = plan_gateway_recovery(Some("s1"), None, &second.attempts, 3_000);
    assert!(third.recover);
    assert_eq!(third.attempts.len(), RECOVERY_LIMIT);

    let exhausted = plan_gateway_recovery(Some("s1"), None, &third.attempts, 4_000);
    assert!(!exhausted.recover);
    assert_eq!(exhausted.attempts.len(), RECOVERY_LIMIT);

    let after_window = plan_gateway_recovery(
        Some("s1"),
        None,
        &third.attempts,
        1_000 + RECOVERY_WINDOW_MS,
    );
    assert!(after_window.recover);
    assert_eq!(
        after_window.attempts,
        vec![2_000, 3_000, 1_000 + RECOVERY_WINDOW_MS]
    );

    assert_eq!(reconnect_delay_ms(1), 100);
    assert!(reconnect_delay_ms(3) >= reconnect_delay_ms(2));
}

#[test]
fn disconnect_schedules_bounded_reconnect_and_preserves_live_turn() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hello");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    app.on_event_params(&event("message.delta", sid, 2, json!({"text": "partial"})));
    app.on_event_params(&event(
        "tool.start",
        sid,
        3,
        json!({"tool_id": "t1", "name": "read_file"}),
    ));

    let now = 10_000;
    let effects = app.on_disconnected("socket closed", now);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Reconnect { delay_ms: 100 }]
    ));
    assert!(matches!(
        app.connection,
        ConnectionState::Reconnecting { attempt: 1 }
    ));
    assert_eq!(app.streaming.as_ref().unwrap().text, "partial");
    assert!(app.running);
    assert_eq!(app.transcript.last().unwrap().role, hermes_tui::Role::User);

    // Reconnect: capabilities + recover-resume, keeping local live state.
    let effects = app.on_connected(now + 100);
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ResumeSession { target, recover: true, .. }, method, .. }
            if method == "session.resume" && target == sid
    )));
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 0,
            "messages": [],
            "running": true,
            "status": "working",
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"},
            "open_requests": []
        })),
    );
    let sync_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SyncEvents { apply: true, .. },
                method,
                params,
            } if method == "session.events.since" => {
                assert_eq!(params["last_seen"], 3);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("replay sync effect");
    // Missed events from the still-running turn replay without duplicating the user prompt.
    let effects = app.on_response(
        sync_tag,
        Ok(json!({
            "events": [
                event("message.delta", sid, 4, json!({"text": " continued"})),
                event("tool.complete", sid, 5, json!({"tool_id": "t1", "name": "read_file"})),
                event("message.complete", sid, 6, json!({
                    "text": "partial continued",
                    "status": "complete",
                    "response_previewed": true
                }))
            ],
            "latest_seq": 6,
            "truncated": false,
            "epoch": "epoch-1",
            "open_requests": []
        })),
    );
    assert!(effects.is_empty());
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert_eq!(app.last_seq, 6);
    let users = app
        .transcript
        .iter()
        .filter(|entry| entry.role == hermes_tui::Role::User)
        .count();
    assert_eq!(users, 1);
    let assistant = app
        .transcript
        .iter()
        .rev()
        .find(|entry| entry.role == hermes_tui::Role::Assistant)
        .unwrap();
    assert_eq!(assistant.text, "partial continued");
    assert_eq!(assistant.tools.len(), 1);
    assert_eq!(
        assistant.tools[0].status,
        hermes_tui::protocol::ToolStatus::Complete
    );

    // Exhaust the recovery budget.
    let mut now = 20_000;
    for attempt in 1..=RECOVERY_LIMIT + 1 {
        app.running = true;
        app.streaming = Some(hermes_tui::StreamingTurn::default());
        let effects = app.on_disconnected("dropped", now);
        if attempt <= RECOVERY_LIMIT {
            assert!(matches!(effects.as_slice(), [Effect::Reconnect { .. }]));
        } else {
            assert!(effects.is_empty());
        }
        now += 100;
    }
    assert!(matches!(
        app.connection,
        ConnectionState::Disconnected { .. }
    ));
}

#[test]
fn resume_snapshot_is_authoritative_when_turn_finished_offline_and_missing_session_recovers() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hi");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));

    app.on_disconnected("lost", 1_000);
    let effects = app.on_connected(1_200);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    // Turn completed while offline: snapshot carries the full transcript.
    let effects = app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "hi"},
                {"role": "assistant", "text": "finished offline"}
            ],
            "running": false,
            "status": "idle",
            "info": {"model": "fake-model", "provider": "fixture", "title": "Test Chat"},
            "open_requests": []
        })),
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request {
            tag: RequestTag::SyncEvents { apply: false, .. },
            ..
        }
    )));
    assert!(!app.running);
    assert!(app.streaming.is_none());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text == "finished offline")
    );
    // Old events must not be replayed into the snapshot-derived transcript.
    let sync_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SyncEvents { .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(
        sync_tag,
        Ok(json!({
            "events": [
                event("message.delta", sid, 1, json!({"text": "stale"})),
                event("message.complete", sid, 2, json!({"text": "stale"}))
            ],
            "latest_seq": 2,
            "truncated": false,
            "epoch": "epoch",
            "open_requests": []
        })),
    );
    assert!(effects.is_empty());
    assert!(!app.transcript.iter().any(|entry| entry.text == "stale"));
    assert_eq!(app.last_seq, 2);

    // A reconnected gateway that forgot the live session starts a fresh one.
    app.on_disconnected("restarted", 2_000);
    let effects = app.on_connected(2_100);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { recover: true, .. },
                ..
            } => Some(tag.clone()),
            _ => None,
        })
        .unwrap();
    let effects = app.on_response(resume_tag, Err(RpcError::new(4007, "session not found")));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request { tag: RequestTag::CreateSession { announce: true, .. }, method, .. }]
            if method == "session.create"
    ));
    assert!(app.session_id.is_none());
}

#[test]
fn interrupt_clear_exit_and_line_continuation_keys() {
    let mut app = boot_app();
    type_text(&mut app, "line\\");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input, "line\n");
    type_text(&mut app, "more");
    assert_eq!(app.input, "line\nmore");
    // Ctrl+C clears a non-empty draft when idle.
    app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.input.is_empty());
    // Ctrl+C with nothing pending exits.
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(effects, vec![Effect::Quit]);
    // Ctrl+L starts a new session.
    let effects = app.handle_key(key(KeyCode::Char('l'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "session.create"
    )));

    // While running Ctrl+C interrupts instead of quitting.
    app.set_input("go");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    let effects = app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request { tag: RequestTag::Interrupt { .. }, method, .. }]
            if method == "session.interrupt"
    ));
    app.set_input("/stop");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Request {
            tag: RequestTag::Interrupt { .. },
            ..
        }]
    ));
}

#[test]
fn transcript_modal_and_small_terminal_rendering() {
    let mut app = boot_app();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: Vec::new(),
        selected: 0,
        ..Default::default()
    });
    let picker = render_app_to_string(&app, 50, 10);
    assert!(picker.contains("No stored sessions"), "{picker}");
    app.overlay = None;

    // A very small terminal still renders without panicking.
    let tiny = render_app_to_string(&app, 20, 5);
    assert!(tiny.contains("connected"), "{tiny}");
    app.set_input("draft");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
    type_text(&mut app, "second line");
    app.notice = None;
    let rendered = render_app_to_string(&app, 60, 14);
    assert!(rendered.contains("draft"), "{rendered}");
    assert!(rendered.contains("second line"), "{rendered}");
    assert!(rendered.contains("Enter send"), "{rendered}");

    // Scrolling moves the transcript window.
    app.set_input("");
    for index in 0..30 {
        app.append_system(format!("system row {index}"));
    }
    let bottom = render_app_to_string(&app, 60, 12);
    assert!(bottom.contains("system row 29"), "{bottom}");
    for _ in 0..5 {
        app.handle_key(key(KeyCode::PageUp, KeyModifiers::NONE));
    }
    let scrolled = render_app_to_string(&app, 60, 12);
    assert!(!scrolled.contains("system row 29"), "{scrolled}");
}

#[test]
fn reset_step_and_cancel_error_frame_imports() {
    // Keep the imported wire helper exercised so protocol error handling stays bounded.
    let frame = error_frame(json!(7), -32601, "unknown method: x");
    assert_eq!(frame["error"]["code"], -32601);
}

#[test]
fn session_history_and_usage_protocol_parsers_track_gateway_shapes() {
    let history = hermes_tui::protocol::parse_session_history(&json!({
        "count": 2,
        "messages": [
            {"role": "user", "text": "hello"},
            {"role": "assistant", "text": "world"}
        ]
    }));
    assert_eq!(history.count, 2);
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[0].role, "user");
    assert_eq!(history.messages[1].text, "world");

    let usage = hermes_tui::protocol::parse_session_usage(&json!({
        "model": "fake-model",
        "input": 10,
        "output": 4,
        "reasoning": 1,
        "prompt": 12,
        "completion": 4,
        "total": 16,
        "calls": 2,
        "cache_read": 2,
        "cache_write": 0,
        "cost_usd": 0.5
    }));
    assert_eq!(usage.model, "fake-model");
    assert_eq!(usage.total, 16);
    assert_eq!(usage.calls, 2);
    assert_eq!(usage.reasoning, 1);
    assert_eq!(usage.cost_usd, Some(0.5));
}

#[test]
fn slash_palette_aliases_and_help_cover_new_commands() {
    let mut app = boot_app();
    for (prefix, canonical) in [
        ("/comp", "compress"),
        ("/compact", "compress"),
        ("/rew", "rewind"),
        ("/bran", "branch"),
        ("/fork", "branch"),
        ("/cro", "cron"),
        ("/appr", "approvals"),
    ] {
        app.set_input(prefix);
        let matches = app.palette_matches();
        assert!(
            matches.iter().any(|command| command.name == canonical),
            "{prefix} matched {matches:?}"
        );
    }
    app.set_input("/help");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    let rendered = render_app_to_string(&app, 200, 60);
    assert!(rendered.contains("/rewind"), "{rendered}");
    assert!(rendered.contains("/branch"), "{rendered}");
    assert!(rendered.contains("/compress"), "{rendered}");
    assert!(rendered.contains("aliases: /compact"), "{rendered}");
    assert!(rendered.contains("aliases: /fork"), "{rendered}");
    assert!(rendered.contains("/cron"), "{rendered}");
}

#[test]
fn slash_branch_response_switches_to_the_child_session() {
    let mut app = boot_app();
    let parent = app.session_id.clone().unwrap();
    app.set_input("/branch Copy");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "branch Copy" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for branch");
    let child = "child-session-123456";
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "output": "⑂ Branched to Copy (1 message copied)\nOriginal: parent\nBranch: child-session-123456",
            "branched_session_id": child,
            "branched_from": parent
        })),
    );
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Branched to Copy"))
    );
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                params,
            } if method == "session.resume" => {
                assert_eq!(target, child);
                assert_eq!(params["session_id"], child);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("branch switches with session.resume");
    assert_eq!(app.notice.as_deref(), Some("Switching to branch…"));
    app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": child,
            "message_count": 1,
            "messages": [{"role": "user", "text": "hello"}],
            "info": {"model": "fake-model", "provider": "fixture", "title": "Copy"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(app.session_id.as_deref(), Some(child));
    assert!(app.transcript.iter().any(|entry| entry.text == "hello"));
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("Session resumed"))
    );
}

#[test]
fn slash_rewind_fork_prefills_and_switches_while_preserving_input() {
    let mut app = boot_app();
    app.set_input("/rewind fork 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "rewind fork 2" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for rewind fork");
    let child = "fork-session-123456";
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "type": "prefill",
            "message": "second prompt",
            "notice": "⑂ Forked before prompt 2; the original session is unchanged.",
            "branched_session_id": child
        })),
    );
    assert_eq!(app.input, "second prompt");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Forked before prompt 2"))
    );
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { target, .. },
                method,
                ..
            } if method == "session.resume" => {
                assert_eq!(target, child);
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("fork switches to child");
    app.on_response(
        resume_tag,
        Ok(json!({
            "session_id": child,
            "message_count": 2,
            "messages": [
                {"role": "user", "text": "first"},
                {"role": "assistant", "text": "one"}
            ],
            "info": {"title": "branch"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(app.session_id.as_deref(), Some(child));
    assert_eq!(app.input, "second prompt");
}

#[test]
fn slash_compress_and_backend_errors_surface_clear_output() {
    let mut app = boot_app();
    app.set_input("/compress");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "compress" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for compress");
    let effects = app.on_response(
        slash_tag,
        Ok(json!({
            "output": "Compression is not supported by this backend yet: use the classic CLI."
        })),
    );
    assert!(effects.is_empty());
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("not supported by this backend yet"))
    );

    app.set_input("/branch");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let slash_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SlashExec { command, .. },
                method,
                ..
            } if method == "slash.exec" && command == "branch" => Some(tag.clone()),
            _ => None,
        })
        .expect("slash.exec effect for branch");
    let effects = app.on_response(slash_tag, Err(RpcError::new(4008, "nothing to branch")));
    assert!(effects.is_empty());
    assert!(
        app.transcript.iter().any(|entry| {
            entry.role == hermes_tui::Role::Error
                && entry.text.contains("/branch failed: nothing to branch")
        }),
        "{:?}",
        app.transcript
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("/branch not available on this backend")
    );
}

#[test]
fn rich_markdown_code_highlighting_and_theme_commands_render() {
    let mut app = boot_app();
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "# Heading\n- bullet with **bold** and `code` and [link](https://example.com)\n```rust\nfn main() { let x = 42; // note\n}\n```\n> quoted line".to_owned(),
        tools: Vec::new(),
    });
    let rendered = render_app_to_string(&app, 90, 32);
    assert!(rendered.contains("Heading"), "{rendered}");
    assert!(rendered.contains("• bullet"), "{rendered}");
    assert!(rendered.contains("bold"), "{rendered}");
    assert!(rendered.contains("code"), "{rendered}");
    assert!(
        rendered.contains("link (https://example.com)"),
        "{rendered}"
    );
    assert!(rendered.contains("┌─ rust"), "{rendered}");
    assert!(rendered.contains("fn main"), "{rendered}");
    assert!(rendered.contains("42"), "{rendered}");
    assert!(rendered.contains("│ quoted line"), "{rendered}");
    assert!(!rendered.contains("```"), "{rendered}");

    // Keyword/string/number/comment token styles are exposed for code fences.
    let palette = hermes_tui::theme::DARK_PALETTE;
    let base = ratatui::style::Style::default();
    let spans = hermes_tui::markdown::highlight_code_line(
        "fn main() { let x = 42; }",
        "rust",
        &palette,
        base,
    );
    let keyword = spans
        .iter()
        .find(|span| span.content.as_ref() == "fn")
        .unwrap();
    assert_eq!(keyword.style.fg, Some(palette.syntax_keyword));
    let number = spans
        .iter()
        .find(|span| span.content.as_ref() == "42")
        .unwrap();
    assert_eq!(number.style.fg, Some(palette.syntax_number));
    let comment_spans =
        hermes_tui::markdown::highlight_code_line("// comment", "rust", &palette, base);
    assert_eq!(comment_spans[0].style.fg, Some(palette.syntax_comment));

    let dark_user = app.theme.palette.user;
    app.set_input("/theme light");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);
    assert_ne!(app.theme.palette.user, dark_user);
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Theme set to light"))
    );
    app.set_input("/theme");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Theme: light"))
    );
    app.set_input("/theme neon");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("/theme [dark|light|auto]"))
    );

    // Pure auto-detection respects explicit overrides and COLORFGBG.
    assert!(hermes_tui::theme::detect_light_mode(|name| {
        (name == "HERMES_TUI_THEME").then(|| "light".to_owned())
    }));
    assert!(!hermes_tui::theme::detect_light_mode(|name| {
        (name == "COLORFGBG").then(|| "15;0".to_owned())
    }));
    assert!(hermes_tui::theme::detect_light_mode(|name| {
        (name == "COLORFGBG").then(|| "0;15".to_owned())
    }));
}

#[test]
fn queue_editing_steer_and_status_commands() {
    let mut app = boot_app();
    let sid = "sess-1234567890abcdef";
    app.set_input("hello");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    app.on_event_params(&event("message.start", sid, 1, json!({})));
    assert!(app.running);

    type_text(&mut app, "first queued");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    type_text(&mut app, "second queued");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 2);
    assert!(render_app_to_string(&app, 80, 20).contains("2 queued"));

    app.set_input("/queue");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let rendered = render_app_to_string(&app, 90, 30);
    assert!(rendered.contains("Queued messages (2)"), "{rendered}");
    assert!(rendered.contains("first queued"), "{rendered}");

    app.set_input("/queue edit 1 edited first");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued[0], "edited first");
    app.set_input("/queue move 1 2");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued[0], "second queued");
    assert_eq!(app.queued[1], "edited first");
    app.set_input("/queue remove 2");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 1);
    app.set_input("/queue add third");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.queued.len(), 2);

    // Steer a queued item through session.steer, then a direct /steer.
    app.set_input("/queue steer 2");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (steer_tag, steer_params) = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Steer { .. },
                method,
                params,
            } if method == "session.steer" => Some((tag.clone(), params.clone())),
            _ => None,
        })
        .expect("queue steer effect");
    assert_eq!(steer_params["text"], "third");
    assert_eq!(app.queued.len(), 1);
    app.on_response(steer_tag, Ok(json!({"status": "queued", "text": "third"})));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Steer queued"))
    );

    app.set_input("/steer focus on tests");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let steer_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::Steer { .. },
                method,
                params,
            } if method == "session.steer" => {
                assert_eq!(params["text"], "focus on tests");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("direct steer effect");
    // A rejected steer requeues the words so they are not lost.
    app.on_response(steer_tag, Ok(json!({"status": "rejected"})));
    assert!(app.queued.iter().any(|item| item == "focus on tests"));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("queued"))
    );

    app.set_input("/queue clear");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.queued.is_empty());
    app.set_input("/queue list");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Queue is empty"))
    );
}

#[test]
fn copy_export_and_slash_palette_enhancements() {
    let mut app = boot_app();
    let dir = tempfile::tempdir().unwrap();
    app.append_system("hello there");
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::User,
        text: "question".to_owned(),
        tools: Vec::new(),
    });
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "first reply".to_owned(),
        tools: Vec::new(),
    });
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "## second reply".to_owned(),
        tools: Vec::new(),
    });

    app.set_input("/copy");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::CopyText { text }
        }] if text == "## second reply"
    ));
    app.set_input("/copy 1");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Local {
            action: hermes_tui::LocalAction::CopyText { text }
        }] if text == "first reply"
    ));
    app.set_input("/copy all");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let Effect::Local {
        action: hermes_tui::LocalAction::CopyText { text },
    } = &effects[0]
    else {
        panic!("expected copy effect: {effects:?}");
    };
    assert!(text.contains("# Test Chat"));
    assert!(text.contains("first reply"));

    let export_path = dir.path().join("transcript.md");
    app.set_input(format!("/export {}", export_path.display()));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let Effect::Local {
        action: hermes_tui::LocalAction::WriteFile { path, content },
    } = &effects[0]
    else {
        panic!("expected write effect: {effects:?}");
    };
    assert_eq!(path, &export_path.to_string_lossy());
    assert!(content.contains("# Test Chat"));
    assert!(content.contains("## User"));
    assert!(content.contains("hello there"));
    assert!(content.contains("## Hermes"));
    assert!(content.contains("first reply"));

    // Palette matches aliases, name substrings and descriptions.
    app.set_input("/q");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "queue")
    );
    app.set_input("/save");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "export")
    );
    app.set_input("/clipboard");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "copy")
    );
    app.set_input("/expo");
    let rendered = render_app_to_string(&app, 96, 26);
    assert!(rendered.contains("/export"), "{rendered}");
    assert!(rendered.contains("/save"), "{rendered}");

    // Clipboard command ladders are platform-specific and ordered.
    let mac = hermes_tui::clipboard::candidates("macos", false, false);
    assert_eq!(mac[0].program, "pbcopy");
    let linux = hermes_tui::clipboard::candidates("linux", true, false);
    assert_eq!(linux[0].program, "wl-copy");
    assert_eq!(linux[1].program, "xclip");
    let wsl = hermes_tui::clipboard::candidates("linux", true, true);
    assert_eq!(wsl[0].program, "powershell.exe");
}

#[test]
fn model_picker_panel_uses_model_options_and_config_set() {
    let mut app = boot_app();
    app.set_input("/models");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let options_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ModelOptions,
                method,
                ..
            } if method == "model.options" => Some(tag.clone()),
            _ => None,
        })
        .expect("model.options effect");
    app.on_response(
        options_tag,
        Ok(json!({
            "model": "m1",
            "provider": "acme",
            "providers": [
                {"slug": "acme", "label": "Acme", "models": ["m1", "m2"], "is_current": true, "authenticated": true},
                {"slug": "other", "label": "Other", "models": ["o1"], "is_current": false, "authenticated": false}
            ]
        })),
    );
    assert!(app.panel.is_some());
    let rendered = render_app_to_string(&app, 90, 24);
    assert!(rendered.contains("Models"), "{rendered}");
    assert!(rendered.contains("current: m1 (acme)"), "{rendered}");
    assert!(rendered.contains("m1"), "{rendered}");
    assert!(rendered.contains("m2"), "{rendered}");
    assert!(rendered.contains("needs key"), "{rendered}");

    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let set_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::SetModel { .. },
                method,
                params,
            } if method == "config.set" => {
                assert_eq!(params["key"], "model");
                assert_eq!(params["value"], "m2 --provider acme");
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("config.set model effect");
    assert!(app.panel.is_none());
    app.on_response(
        set_tag,
        Ok(json!({"key": "model", "value": "m2", "provider": "acme"})),
    );
    assert_eq!(app.session_info.model, "m2");
    assert_eq!(app.session_info.provider, "acme");
    assert!(
        app.transcript
            .iter()
            .any(|entry| entry.text.contains("Model set to m2 (acme)"))
    );
    let rendered = render_app_to_string(&app, 90, 24);
    assert!(rendered.contains("m2 (acme)"), "{rendered}");

    // Bare /model also opens the picker; Esc cancels it.
    app.set_input("/model");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "model.options"
    )));
    app.on_response(
        RequestTag::ModelOptions,
        Ok(json!({"model": "m2", "provider": "acme", "providers": []})),
    );
    assert!(app.panel.is_none());
    // Existing /model <arg> still falls through to slash.exec.
    app.set_input("/model gpt");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "slash.exec"
    )));
}

fn saved_state_effect(effects: &[Effect]) -> Option<hermes_tui::TuiState> {
    effects.iter().rev().find_map(|effect| match effect {
        Effect::Local {
            action: hermes_tui::LocalAction::SaveState { state, .. },
        } => Some(state.clone()),
        _ => None,
    })
}

fn picker_rows() -> Vec<hermes_tui::protocol::SessionRow> {
    vec![
        hermes_tui::protocol::SessionRow {
            id: "alpha-session-111111".to_owned(),
            title: "Alpha planning".to_owned(),
            preview: "design docs".to_owned(),
            message_count: 3,
            pinned: true,
            ..Default::default()
        },
        hermes_tui::protocol::SessionRow {
            id: "beta-session-222222".to_owned(),
            title: "Beta review".to_owned(),
            preview: "test notes".to_owned(),
            message_count: 2,
            ..Default::default()
        },
        hermes_tui::protocol::SessionRow {
            id: "gamma-session-333333".to_owned(),
            title: "Gamma archived".to_owned(),
            preview: "old".to_owned(),
            message_count: 1,
            archived: true,
            ..Default::default()
        },
    ]
}

#[test]
fn rich_markdown_tables_math_images_and_diff_render_in_transcript() {
    let mut app = boot_app();
    app.transcript.push(hermes_tui::TranscriptEntry {
        role: hermes_tui::Role::Assistant,
        text: "| Name | Value |\n| --- | --- |\n| **alpha** | `1` |\n| beta | 2 |\n\n$$\n\\sum_{i=1}^n x_i \\leq \\frac{a+b}{c}\n$$\n\nInline $\\mathbb{R}$ and ![chart](chart.png)\n\n- [x] done\n- [ ] todo\n\n```diff\n+added line\n-removed line\n```"
            .to_owned(),
        tools: Vec::new(),
    });
    let rendered = render_app_to_string(&app, 100, 42);
    assert!(rendered.contains("Name"), "{rendered}");
    assert!(rendered.contains("alpha"), "{rendered}");
    assert!(rendered.contains("1"), "{rendered}");
    assert!(rendered.contains("beta"), "{rendered}");
    assert!(rendered.contains("∑ᵢ₌₁ⁿ"), "{rendered}");
    assert!(rendered.contains("(a+b)/c"), "{rendered}");
    assert!(rendered.contains("ℝ"), "{rendered}");
    assert!(rendered.contains("[image: chart] chart.png"), "{rendered}");
    assert!(rendered.contains("☑ done"), "{rendered}");
    assert!(rendered.contains("☐ todo"), "{rendered}");
    assert!(rendered.contains("+added line"), "{rendered}");
    assert!(rendered.contains("-removed line"), "{rendered}");
    assert!(!rendered.contains("**alpha**"), "{rendered}");
}

#[test]
fn theme_and_queue_state_persist_and_queue_recovers_on_resume() {
    let dir = tempfile::tempdir().unwrap();
    let mut initial = hermes_tui::TuiState::new();
    initial.set_theme(hermes_tui::ThemeName::Light);
    let mut app = boot_app_with(hermes_tui::AppOptions {
        initial_state: initial,
        state_dir: Some(dir.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);

    app.set_input("/theme dark");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("theme save effect");
    assert_eq!(saved.theme.as_deref(), Some("dark"));
    saved.save(dir.path()).unwrap();
    let loaded = hermes_tui::TuiState::load(dir.path());
    assert_eq!(loaded.theme_name(), Some(hermes_tui::ThemeName::Dark));

    // Explicit environment override outranks persisted state.
    let overridden = App::with_options(hermes_tui::AppOptions {
        initial_state: loaded,
        initial_theme: Some(hermes_tui::ThemeName::Dark),
        ..hermes_tui::AppOptions::interactive()
    });
    assert_eq!(overridden.theme.name, hermes_tui::ThemeName::Dark);
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_THEME").then(|| "light".to_owned())
        }) == Some(hermes_tui::ThemeName::Light)
    );
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_LIGHT").then(|| "1".to_owned())
        }) == Some(hermes_tui::ThemeName::Light)
    );
    assert!(
        hermes_tui::theme::env_theme_override(|key| {
            (key == "HERMES_TUI_THEME").then(|| "bogus".to_owned())
        })
        .is_none()
    );

    // Queue mutations persist immediately when a state dir is configured.
    let dir2 = tempfile::tempdir().unwrap();
    let mut app = boot_app_with(hermes_tui::AppOptions {
        state_dir: Some(dir2.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let sid = "sess-1234567890abcdef";
    app.set_input("run");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let (tag, _) = submit_effect(&effects);
    app.on_response(tag, Ok(json!({"status": "streaming"})));
    type_text(&mut app, "queued one");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("queue save effect");
    assert_eq!(saved.queue_for(sid), vec!["queued one"]);
    saved.save(dir2.path()).unwrap();

    let loaded = hermes_tui::TuiState::load(dir2.path());
    let mut resumed = App::with_options(hermes_tui::AppOptions {
        initial_session: Some(sid.to_owned()),
        initial_state: loaded,
        state_dir: Some(dir2.path().to_path_buf()),
        ..hermes_tui::AppOptions::interactive()
    });
    let effects = resumed.on_connected(2_000);
    let resume_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ResumeSession { .. },
                method,
                ..
            } if method == "session.resume" => Some(tag.clone()),
            _ => None,
        })
        .expect("resume effect");
    resumed.on_response(
        resume_tag,
        Ok(json!({
            "session_id": sid,
            "message_count": 0,
            "messages": [],
            "info": {"model": "fake-model", "provider": "fixture", "cwd": "/tmp/project"},
            "running": false,
            "status": "idle",
            "open_requests": []
        })),
    );
    assert_eq!(
        resumed.queued.iter().cloned().collect::<Vec<_>>(),
        vec!["queued one"]
    );
    assert!(
        resumed
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Restored 1 queued message")),
        "{:?}",
        resumed.transcript
    );
    let rendered = render_app_to_string(&resumed, 80, 20);
    assert!(rendered.contains("1 queued"), "{rendered}");

    resumed.set_input("/queue clear");
    let effects = resumed.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let saved = saved_state_effect(&effects).expect("clear save effect");
    assert!(saved.queue_for(sid).is_empty());
    assert!(resumed.queued.is_empty());
}

#[test]
fn session_picker_search_bulk_rename_archive_delete_export_and_refresh() {
    let mut app = boot_app();
    let rows = picker_rows();
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char('/'), KeyModifiers::NONE));
    assert!(app.overlay.as_ref().unwrap().search_mode);
    type_text(&mut app, "beta");
    assert_eq!(app.overlay.as_ref().unwrap().query, "beta");
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Search: beta"), "{rendered}");
    assert!(rendered.contains("Beta review"), "{rendered}");
    assert!(!rendered.contains("Alpha planning"), "{rendered}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!app.overlay.as_ref().unwrap().search_mode);
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ResumeSession { target, .. },
            method,
            ..
        }) if method == "session.resume" && target == "beta-session-222222"
    ));
    assert!(app.overlay.is_none());

    // Bulk mark + archive.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE));
    assert_eq!(app.overlay.as_ref().unwrap().marked.len(), 2);
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("2 marked"), "{rendered}");
    let effects = app.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(effects.len(), 2);
    assert!(effects.iter().all(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ArchiveSession { archived: true, .. }, method, .. }
            if method == "session.archive"
    )));
    for effect in effects {
        let Effect::Request {
            tag: tag @ RequestTag::ArchiveSession { .. },
            ..
        } = effect
        else {
            continue;
        };
        app.on_response(tag, Ok(json!({"archived": true})));
    }
    assert!(app.overlay.as_ref().unwrap().rows[0].archived);
    assert!(app.overlay.as_ref().unwrap().rows[1].archived);
    assert!(app.overlay.as_ref().unwrap().visible_indices().is_empty());
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("No matching sessions"), "{rendered}");

    // Toggle archived view reloads including archived rows and shows markers.
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::NONE));
    assert!(matches!(
        effects.first(),
        Some(Effect::Request {
            tag: RequestTag::ListSessionsIncludeArchived,
            method,
            params,
        }) if method == "session.list" && params["include_archived"] == true
    ));
    app.on_response(
        RequestTag::ListSessionsIncludeArchived,
        Ok(json!({"sessions": [
            {"id": "gamma-session-333333", "title": "Gamma archived", "archived": true, "message_count": 1},
            {"id": "alpha-session-111111", "title": "Alpha planning", "pinned": true, "message_count": 3}
        ]})),
    );
    assert!(app.overlay.as_ref().unwrap().include_archived);
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Gamma archived"), "{rendered}");
    assert!(rendered.contains("(archived)"), "{rendered}");
    assert!(rendered.contains("★"), "{rendered}");

    // Unarchive an archived row.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: vec![hermes_tui::protocol::SessionRow {
            id: "gamma-session-333333".to_owned(),
            title: "Gamma archived".to_owned(),
            archived: true,
            ..Default::default()
        }],
        include_archived: true,
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('u'), KeyModifiers::NONE));
    let unarchive_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ArchiveSession { archived, .. },
                method,
                ..
            } if method == "session.archive" && !*archived => Some(tag.clone()),
            _ => None,
        })
        .expect("unarchive effect");
    app.on_response(unarchive_tag, Ok(json!({"archived": false})));
    assert!(!app.overlay.as_ref().unwrap().rows[0].archived);

    // Rename editing prefill and save.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay.as_ref().unwrap().editor,
        hermes_tui::PickerEditor::Rename { ref input } if input == "Alpha planning"
    ));
    type_text(&mut app, "!");
    let effects = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let rename_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::RenameSession { title, .. },
                method,
                params,
            } if method == "session.title"
                && params["title"] == "Alpha planning!"
                && title == "Alpha planning!" =>
            {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("rename effect");
    app.on_response(rename_tag, Ok(json!({"title": "Alpha planning!"})));
    assert_eq!(
        app.overlay.as_ref().unwrap().rows[0].title,
        "Alpha planning!"
    );
    let rendered = render_app_to_string(&app, 96, 24);
    assert!(rendered.contains("Alpha planning!"), "{rendered}");

    // Two-press delete.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    let effects = app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert!(app.overlay.as_ref().unwrap().confirm_delete);
    let effects = app.handle_key(key(KeyCode::Char('d'), KeyModifiers::NONE));
    let delete_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::DeleteSession { session_id },
                method,
                ..
            } if method == "session.delete" && session_id == "beta-session-222222" => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("delete effect");
    app.on_response(delete_tag, Ok(json!({"deleted": "beta-session-222222"})));
    assert!(
        app.overlay
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .all(|row| row.id != "beta-session-222222")
    );

    // Export selected session history to markdown.
    app.overlay = Some(hermes_tui::SessionPickerState {
        rows: rows.clone(),
        ..Default::default()
    });
    let effects = app.handle_key(key(KeyCode::Char('e'), KeyModifiers::NONE));
    let export_tag = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request {
                tag: tag @ RequestTag::ExportSessionHistory { session_id, .. },
                method,
                ..
            } if method == "session.history" && session_id == "alpha-session-111111" => {
                Some(tag.clone())
            }
            _ => None,
        })
        .expect("export history effect");
    let effects = app.on_response(
        export_tag,
        Ok(json!({
            "count": 2,
            "messages": [
                {"role": "user", "text": "hello"},
                {"role": "assistant", "text": "reply"}
            ]
        })),
    );
    let Effect::Local {
        action: hermes_tui::LocalAction::WriteFile { path, content },
    } = &effects[0]
    else {
        panic!("expected export write effect: {effects:?}");
    };
    assert!(path.ends_with("hermes-session-alpha-sessio.md"), "{path}");
    assert!(content.contains("# Alpha planning"), "{content}");
    assert!(content.contains("hello"), "{content}");
    assert!(content.contains("reply"), "{content}");
}

#[test]
fn transcript_search_panel_help_shortcuts_and_new_slash_commands() {
    let mut app = boot_app();
    for index in 0..30 {
        app.transcript.push(hermes_tui::TranscriptEntry {
            role: if index % 2 == 0 {
                hermes_tui::Role::User
            } else {
                hermes_tui::Role::Assistant
            },
            text: if index == 20 {
                "needle target".to_owned()
            } else {
                format!("filler line {index}")
            },
            tools: Vec::new(),
        });
    }
    let effects = app.handle_key(key(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert!(matches!(
        app.panel,
        Some(hermes_tui::PanelState::TranscriptSearch(_))
    ));
    type_text(&mut app, "needle");
    let rendered = render_app_to_string(&app, 80, 16);
    assert!(rendered.contains("Search: needle"), "{rendered}");
    assert!(rendered.contains("needle target"), "{rendered}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.panel.is_none());
    assert_eq!(app.focused_entry, Some(20));
    let rendered = render_app_to_string(&app, 80, 16);
    assert!(rendered.contains("needle target"), "{rendered}");
    app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    assert!(app.focused_entry.is_none());
    app.handle_key(key(KeyCode::Home, KeyModifiers::CONTROL));
    assert!(app.scroll_from_bottom > 0);
    app.handle_key(key(KeyCode::End, KeyModifiers::CONTROL));
    assert_eq!(app.scroll_from_bottom, 0);

    let effects = app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert_eq!(app.input, "/");
    assert!(!app.palette_matches().is_empty());
    app.set_input("");
    let effects = app.handle_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { method, .. } if method == "model.options"
    )));
    let effects = app.handle_key(key(KeyCode::Char('x'), KeyModifiers::CONTROL));
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Request { tag: RequestTag::ListSessions, method, .. } if method == "session.list"
    )));

    app.set_input("/keys");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.panel, Some(hermes_tui::PanelState::Help)));
    let rendered = render_app_to_string(&app, 120, 70);
    assert!(rendered.contains("Help & Keys"), "{rendered}");
    assert!(rendered.contains("Local commands"), "{rendered}");
    assert!(rendered.contains("Ctrl+F search"), "{rendered}");
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());

    app.set_input("/search needle");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        app.panel,
        Some(hermes_tui::PanelState::TranscriptSearch(_))
    ));
    if let Some(hermes_tui::PanelState::TranscriptSearch(search)) = &app.panel {
        assert_eq!(search.query, "needle");
        assert!(search.matches.contains(&20));
    }
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.panel.is_none());

    app.set_input("/colors light");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.theme.name, hermes_tui::ThemeName::Light);
}

#[test]
fn slash_palette_ranking_aliases_and_descriptions_cover_new_commands() {
    let mut app = boot_app();
    app.set_input("/");
    let all = app.palette_matches();
    assert!(all.iter().any(|command| command.name == "search"));
    assert!(all.iter().any(|command| command.name == "keys"));
    assert!(
        all.iter()
            .find(|command| command.name == "search")
            .is_some_and(|command| command.aliases.contains(&"find"))
    );
    app.set_input("/q");
    assert_eq!(app.palette_matches()[0].name, "queue");
    app.set_input("/s");
    assert_eq!(app.palette_matches()[0].name, "steer");
    app.set_input("/colors");
    assert_eq!(app.palette_matches()[0].name, "theme");
    app.set_input("/hotkeys");
    assert_eq!(app.palette_matches()[0].name, "keys");
    app.set_input("/find");
    assert_eq!(app.palette_matches()[0].name, "search");
    app.set_input("/srch");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "search")
    );
    app.set_input("/clipboard");
    assert!(
        app.palette_matches()
            .iter()
            .any(|command| command.name == "copy")
    );
    app.set_input("/");
    let rendered = render_app_to_string(&app, 100, 20);
    assert!(rendered.contains("/search"), "{rendered}");
    assert!(rendered.contains("search the transcript"), "{rendered}");
    assert!(rendered.contains("/keys"), "{rendered}");
}
