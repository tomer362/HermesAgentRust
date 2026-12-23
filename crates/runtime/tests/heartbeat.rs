#![forbid(unsafe_code)]

use std::sync::Arc;

use hermes_runtime::clock::{Clock, FakeClock};
use hermes_runtime::heartbeat::{
    HEARTBEAT_PROMPT_TEMPLATE, HeartbeatManager, HeartbeatState, MIN_INTERVAL_SECONDS,
    format_interval, heartbeat_key, load_heartbeat, migrate_heartbeat_to_session, parse_interval,
};
use hermes_runtime::state_meta::{MemoryStateMeta, StateMetaStore};

fn manager(session: &str, store: Arc<MemoryStateMeta>, clock: Arc<FakeClock>) -> HeartbeatManager {
    HeartbeatManager::new(
        session,
        store as Arc<dyn StateMetaStore>,
        clock as Arc<dyn Clock>,
    )
}

#[test]
fn interval_parsing_and_formatting_match_upstream() {
    for (text, expected) in [
        ("10m", 600),
        ("every 10m", 600),
        ("2h", 7200),
        ("every 2 hours", 7200),
        ("1d", 86400),
        ("90 minutes", 5400),
        ("600s", 600),
        ("1.5h", 5400),
    ] {
        assert_eq!(parse_interval(text), Some(expected), "{text}");
    }
    for text in ["", "banana", "check CI", "every", "m10"] {
        assert_eq!(parse_interval(text), None, "{text}");
    }
    assert_eq!(parse_interval("5s"), Some(-1));
    assert_eq!(parse_interval("30s"), Some(-1));
    assert_eq!(
        parse_interval(&format!("{MIN_INTERVAL_SECONDS}s")),
        Some(MIN_INTERVAL_SECONDS)
    );
    assert_eq!(format_interval(600), "10m");
    assert_eq!(format_interval(7200), "2h");
    assert_eq!(format_interval(86400), "1d");
    assert_eq!(format_interval(90), "90s");
}

#[test]
fn heartbeat_state_roundtrip_due_anchor_and_prompt() {
    let mut state = HeartbeatState {
        prompt: "check CI".to_owned(),
        interval_seconds: 600,
        created_at: 1000.0,
        ..HeartbeatState::default()
    };
    assert!(!state.is_due(1001.0));
    assert!(state.is_due(1601.0));
    state.last_fired_at = 1601.0;
    assert!(!state.is_due(1700.0));
    assert!(state.is_due(2201.0));
    state.status = "paused".to_owned();
    assert!(!state.is_due(100_000.0));

    let loaded = HeartbeatState::from_json(&state.to_json()).unwrap();
    assert_eq!(loaded.prompt, "check CI");
    assert_eq!(loaded.interval_seconds, 600);
    assert_eq!(loaded.status, "paused");

    let prompt = HeartbeatState {
        prompt: "check the deploy".to_owned(),
        interval_seconds: 600,
        ..HeartbeatState::default()
    }
    .render_prompt();
    assert_eq!(
        prompt,
        HEARTBEAT_PROMPT_TEMPLATE
            .replace("{interval}", "10m")
            .replace("{prompt}", "check the deploy")
    );
}

#[test]
fn manager_lifecycle_persists_and_rejects_bad_input() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let mut mgr = manager("hb-life", store.clone(), clock.clone());
    assert!(mgr.set("", 600).is_err());
    assert!(mgr.set("ok", 5).unwrap_err().contains("at least 60s"));
    let state = mgr.set("watch CI", 600).unwrap();
    assert_eq!(state.status, "active");
    assert!(mgr.is_active());
    assert!(mgr.status_line().contains("Heartbeat (every 10m"));

    let mut reloaded = manager("hb-life", store.clone(), clock.clone());
    assert_eq!(reloaded.state().unwrap().prompt, "watch CI");
    reloaded.pause().unwrap();
    assert!(!reloaded.is_active());
    assert!(reloaded.has_heartbeat());
    reloaded.resume().unwrap();
    assert!(reloaded.is_active());
    assert!(reloaded.clear());
    assert!(!reloaded.has_heartbeat());
    assert!(load_heartbeat(&*store, "hb-life").is_none());
}

#[test]
fn due_prompt_fires_once_coalesces_and_can_be_abandoned() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let mut mgr = manager("hb-due", store.clone(), clock.clone());
    mgr.set("tick", 600).unwrap();
    assert!(mgr.due_prompt(None).is_none());
    clock.advance(601.0);
    let prompt = mgr.due_prompt(None).unwrap();
    assert!(prompt.contains("tick"));
    assert_eq!(mgr.state().unwrap().fire_count, 1);
    assert!(mgr.due_prompt(None).is_none());
    // Missed ticks coalesce: jumping 5 intervals still fires once.
    clock.advance(600.0 * 5.0);
    assert!(mgr.due_prompt(None).is_some());
    assert_eq!(mgr.state().unwrap().fire_count, 2);
    assert!(mgr.due_prompt(None).is_none());

    // Abandon rewinds the last fire only when the row has not moved on.
    clock.advance(600.0);
    assert!(mgr.due_prompt(None).is_some());
    assert_eq!(mgr.state().unwrap().fire_count, 3);
    assert!(mgr.abandon_fire());
    assert_eq!(mgr.state().unwrap().fire_count, 2);
    let stored = load_heartbeat(&*store, "hb-due").unwrap();
    assert_eq!(stored.fire_count, 2);
    assert!(!mgr.abandon_fire());
}

#[test]
fn stale_manager_does_not_fire_a_stopped_heartbeat() {
    for (stop, stored) in [("clear", None), ("pause", Some("paused"))] {
        let store = Arc::new(MemoryStateMeta::new());
        let clock = Arc::new(FakeClock::new(100.0));
        let session = format!("hb-stale-{stop}");
        let mut stale = manager(&session, store.clone(), clock.clone());
        stale.set("tick", 600).unwrap();
        clock.advance(700.0);
        let mut other = manager(&session, store.clone(), clock.clone());
        if stop == "clear" {
            other.clear();
        } else {
            other.pause();
        }
        assert!(stale.due_prompt(None).is_none());
        let loaded = load_heartbeat(&*store, &session);
        assert_eq!(loaded.as_ref().map(|state| state.status.as_str()), stored);
    }
}

#[test]
fn resume_reanchors_instead_of_instant_fire() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let mut mgr = manager("hb-resume", store, clock.clone());
    mgr.set("tick", 600).unwrap();
    clock.advance(3600.0);
    mgr.pause().unwrap();
    mgr.resume().unwrap();
    assert!(mgr.due_prompt(None).is_none());
}

#[test]
fn compression_migration_copies_to_child_and_archives_parent() {
    let store = Arc::new(MemoryStateMeta::new());
    let clock = Arc::new(FakeClock::new(100.0));
    let mut mgr = manager("hb-parent", store.clone(), clock.clone());
    mgr.set("carry me", 600).unwrap();
    assert!(migrate_heartbeat_to_session(
        &*store,
        "hb-parent",
        "hb-child"
    ));
    let child = load_heartbeat(&*store, "hb-child").unwrap();
    assert_eq!(child.prompt, "carry me");
    assert!(load_heartbeat(&*store, "hb-parent").is_none());
    assert_eq!(
        store
            .get(&heartbeat_key("hb-parent"))
            .unwrap()
            .unwrap()
            .contains("cleared"),
        true
    );
    assert!(!migrate_heartbeat_to_session(
        &*store,
        "hb-none",
        "hb-child2"
    ));
    assert!(!migrate_heartbeat_to_session(&*store, "same", "same"));
    let mut migrator = manager("hb-mgr-parent", store.clone(), clock);
    migrator.set("carry too", 600).unwrap();
    assert!(migrator.migrate_to("hb-mgr-child"));
    assert!(migrator.state().is_none());
    assert_eq!(
        load_heartbeat(&*store, "hb-mgr-child").unwrap().prompt,
        "carry too"
    );
}
