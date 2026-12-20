use serde_json::{Value, json};

use super::*;

fn pool_with(keys: &[&str], strategy: Strategy) -> (tempfile::TempDir, Pool) {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = Pool::load(dir.path(), "openrouter", strategy).unwrap();
    for (index, key) in keys.iter().enumerate() {
        pool.add(Credential::api_key(
            format!("k{}", index + 1),
            (*key).to_owned(),
            None,
        ))
        .unwrap();
    }
    (dir, pool)
}

fn picks(pool: &mut Pool, count: usize) -> Vec<String> {
    (0..count)
        .map(|_| pool.select(1000.0).unwrap().unwrap().access_token)
        .collect()
}

#[test]
fn fill_first_keeps_using_the_first_healthy_key() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::FillFirst);
    assert_eq!(picks(&mut pool, 3), ["a", "a", "a"]);
    assert_eq!(pool.entries()[0].request_count, 3);
}

#[test]
fn round_robin_moves_the_pick_to_the_back_and_renumbers() {
    let (dir, mut pool) = pool_with(&["a", "b", "c"], Strategy::RoundRobin);
    assert_eq!(picks(&mut pool, 4), ["a", "b", "c", "a"]);
    let reloaded = Pool::load(dir.path(), "openrouter", Strategy::RoundRobin).unwrap();
    let order: Vec<_> = reloaded
        .entries()
        .iter()
        .map(|entry| (entry.access_token.as_str(), entry.priority))
        .collect();
    assert_eq!(order, [("b", 0), ("c", 1), ("a", 2)]);
}

#[test]
fn least_used_balances_request_counts() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::LeastUsed);
    assert_eq!(picks(&mut pool, 4), ["a", "b", "a", "b"]);
}

#[test]
fn random_only_picks_available_keys() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::Random);
    let id = pool.entries()[0].id.clone();
    pool.mark_exhausted_and_rotate(
        &id,
        &Failure {
            status: Some(429),
            ..Failure::default()
        },
        1000.0,
    )
    .unwrap();
    assert!(picks(&mut pool, 8).iter().all(|key| key == "b"));
}

#[test]
fn strategy_comes_from_config() {
    let config = json!({"credential_pool_strategies": {"openrouter": "round_robin", "x": "bogus"}});
    assert_eq!(
        Strategy::from_config(&config, "openrouter"),
        Strategy::RoundRobin
    );
    assert_eq!(Strategy::from_config(&config, "x"), Strategy::FillFirst);
    assert_eq!(Strategy::from_config(&config, "nous"), Strategy::FillFirst);
}

#[test]
fn exhaustion_ttls_follow_upstream() {
    assert_eq!(exhausted_ttl(Some(401), false, false), 300.0);
    assert_eq!(exhausted_ttl(Some(429), false, false), 3600.0);
    assert_eq!(exhausted_ttl(Some(500), false, false), 3600.0);
    assert_eq!(exhausted_ttl(Some(429), true, false), 60.0);
    assert_eq!(exhausted_ttl(Some(402), true, false), 3600.0);
    assert_eq!(exhausted_ttl(Some(403), true, true), 3600.0);
    assert_eq!(exhausted_ttl(Some(401), true, false), 300.0);
}

#[test]
fn a_rate_limited_key_rotates_and_returns_after_its_cooldown() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::FillFirst);
    let first = pool.select(1000.0).unwrap().unwrap();
    let next = pool
        .mark_exhausted_and_rotate(
            &first.id,
            &Failure {
                status: Some(429),
                message: Some("slow down".into()),
                ..Failure::default()
            },
            1000.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(next.access_token, "b");
    let marked = &pool.entries()[0];
    assert_eq!(marked.last_status.as_deref(), Some(STATUS_EXHAUSTED));
    assert_eq!(marked.last_error_code, Some(429));
    assert_eq!(marked.exhausted_until(false), Some(4600.0));
    assert_eq!(pool.peek(2000.0).unwrap().access_token, "b");
    // After the hour the key is cleared and preferred again.
    assert_eq!(pool.select(4601.0).unwrap().unwrap().access_token, "a");
    assert_eq!(pool.entries()[0].last_status.as_deref(), Some(STATUS_OK));
}

#[test]
fn an_explicit_reset_time_wins_over_the_ttl() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::FillFirst);
    let id = pool.entries()[0].id.clone();
    pool.mark_exhausted_and_rotate(
        &id,
        &Failure {
            status: Some(429),
            reset_at: Some(1100.0),
            ..Failure::default()
        },
        1000.0,
    )
    .unwrap();
    assert_eq!(pool.select(1050.0).unwrap().unwrap().access_token, "b");
    assert_eq!(pool.select(1101.0).unwrap().unwrap().access_token, "a");
}

#[test]
fn entries_sharing_the_failed_key_are_all_marked() {
    let (_dir, mut pool) = pool_with(&["same", "same", "other"], Strategy::FillFirst);
    let id = pool.entries()[0].id.clone();
    let next = pool
        .mark_exhausted_and_rotate(
            &id,
            &Failure {
                status: Some(402),
                ..Failure::default()
            },
            1000.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(next.access_token, "other");
    assert_eq!(
        pool.entries()[1].last_status.as_deref(),
        Some(STATUS_EXHAUSTED)
    );
}

#[test]
fn a_dry_pool_selects_nothing() {
    let (_dir, mut pool) = pool_with(&["a"], Strategy::FillFirst);
    let id = pool.entries()[0].id.clone();
    let next = pool
        .mark_exhausted_and_rotate(
            &id,
            &Failure {
                status: Some(429),
                ..Failure::default()
            },
            1000.0,
        )
        .unwrap();
    assert!(next.is_none());
    // A sole credential's throttle lasts only a minute.
    assert_eq!(pool.entries()[0].exhausted_until(true), Some(1060.0));
    assert_eq!(pool.select(1061.0).unwrap().unwrap().access_token, "a");
}

#[test]
fn dead_manual_entries_leave_rotation_and_are_pruned_after_a_day() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::FillFirst);
    let id = pool.entries()[0].id.clone();
    pool.mark_exhausted_and_rotate(
        &id,
        &Failure {
            status: Some(401),
            reason: Some("invalid_grant".into()),
            dead: true,
            ..Failure::default()
        },
        1000.0,
    )
    .unwrap();
    assert_eq!(pool.select(50_000.0).unwrap().unwrap().access_token, "b");
    assert_eq!(pool.entries().len(), 2);
    assert_eq!(
        pool.select(1000.0 + 86_401.0)
            .unwrap()
            .unwrap()
            .access_token,
        "b"
    );
    assert_eq!(pool.entries().len(), 1);
}

#[test]
fn targets_resolve_by_id_index_then_label() {
    let (_dir, mut pool) = pool_with(&["a", "b"], Strategy::FillFirst);
    let mut labelled = Credential::api_key("2".into(), "c".into(), None);
    labelled.label = "Work".into();
    pool.add(labelled).unwrap();
    let id = pool.entries()[1].id.clone();
    assert_eq!(pool.resolve_target(&id), Ok(1));
    assert_eq!(pool.resolve_target("3"), Ok(2));
    assert_eq!(pool.resolve_target("work"), Ok(2));
    assert_eq!(
        pool.resolve_target("9"),
        Err("No credential #9.".to_owned())
    );
    assert_eq!(
        pool.resolve_target("nope"),
        Err("No credential matching \"nope\".".to_owned())
    );
    assert_eq!(
        pool.resolve_target(" "),
        Err("No credential target provided.".to_owned())
    );
    let mut twin = Credential::api_key("WORK".into(), "d".into(), None);
    twin.label = "WORK".into();
    pool.add(twin).unwrap();
    assert!(
        pool.resolve_target("work")
            .unwrap_err()
            .starts_with("Ambiguous")
    );
}

#[test]
fn remove_and_reset_rewrite_the_pool() {
    let (_dir, mut pool) = pool_with(&["a", "b", "c"], Strategy::FillFirst);
    let id = pool.entries()[0].id.clone();
    pool.mark_exhausted_and_rotate(
        &id,
        &Failure {
            status: Some(429),
            ..Failure::default()
        },
        1000.0,
    )
    .unwrap();
    assert_eq!(pool.reset_statuses(None).unwrap(), 1);
    assert!(pool.entries()[0].last_status.is_none());
    let removed = pool.remove_index(1).unwrap().unwrap();
    assert_eq!(removed.access_token, "b");
    let priorities: Vec<_> = pool.entries().iter().map(|entry| entry.priority).collect();
    assert_eq!(priorities, [0, 1]);
    assert!(pool.remove_index(5).unwrap().is_none());
}

#[test]
fn unknown_fields_and_other_sections_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        auth_path(dir.path()),
        json!({
            "version": 1,
            "providers": {"nous": {"access_token": "x"}},
            "credential_pool": {
                "anthropic": [{"id": "keepme", "access_token": "k"}],
                "openrouter": [{
                    "id": "abc123", "label": "main", "auth_type": "api_key", "priority": 0,
                    "source": "env:OPENROUTER_API_KEY", "access_token": "sk-1",
                    "last_status_at": "2026-01-01T00:00:00+00:00",
                    "model_cooldowns": {"m": 5.0}, "secret_fingerprint": "fp"
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut pool = Pool::load(dir.path(), "openrouter", Strategy::FillFirst).unwrap();
    assert_eq!(pool.entries()[0].last_status_at, Some(1_767_225_600.0));
    pool.select(1000.0).unwrap();
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(dir.path())).unwrap()).unwrap();
    assert_eq!(document["version"], 1);
    assert_eq!(document["providers"]["nous"]["access_token"], "x");
    assert_eq!(document["credential_pool"]["anthropic"][0]["id"], "keepme");
    let row = &document["credential_pool"]["openrouter"][0];
    assert_eq!(row["model_cooldowns"]["m"], 5.0);
    assert_eq!(row["secret_fingerprint"], "fp");
    assert_eq!(row["request_count"], 1);
    // Status fields are always written, null when clear; absent optionals are omitted.
    assert!(row.as_object().unwrap().contains_key("last_error_code"));
    assert!(!row.as_object().unwrap().contains_key("refresh_token"));
}

#[test]
fn a_corrupt_auth_file_is_an_error_not_an_empty_pool() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(auth_path(dir.path()), "[1, 2]").unwrap();
    assert!(Pool::load(dir.path(), "openrouter", Strategy::FillFirst).is_err());
}

#[test]
fn pool_keys_for_routes() {
    assert_eq!(custom_pool_key("My Box", None), "custom:my-box");
    assert_eq!(custom_pool_key("My Box", Some("relay")), "relay");
    assert_eq!(route_pool_key(Some("auto"), None), None);
    assert_eq!(route_pool_key(None, None), None);
    assert_eq!(
        route_pool_key(Some("OpenRouter"), None).as_deref(),
        Some("openrouter")
    );
    assert_eq!(route_pool_key(Some("nous"), None).as_deref(), Some("nous"));
}

#[test]
fn debug_output_hides_secrets() {
    let mut credential = Credential::api_key("main".into(), "sk-secret-value".into(), None);
    credential.refresh_token = Some("refresh-secret".into());
    credential.agent_key = Some("agent-secret".into());
    let shown = format!("{credential:?}");
    assert!(shown.contains("main"));
    assert!(!shown.contains("secret"), "{shown}");
}

#[test]
fn label_from_token_reads_email_like_claims() {
    // {"alg":"none"}.{"email":"me@example.com"}.
    let token = "eyJhbGciOiJub25lIn0.eyJlbWFpbCI6Im1lQGV4YW1wbGUuY29tIn0.sig";
    assert_eq!(super::label_from_token(token, "fallback"), "me@example.com");
    assert_eq!(
        super::label_from_token("sk-ant-oat01-x", "fallback"),
        "fallback"
    );
}

#[test]
fn anthropic_priorities_keep_manual_entries_first() {
    let mut seeded = Credential::api_key("seeded".into(), "k".into(), None);
    seeded.source = "env:ANTHROPIC_API_KEY".into();
    seeded.priority = 0;
    let mut manual = Credential::api_key("manual".into(), "k".into(), None);
    manual.priority = 1;
    let mut entries = vec![seeded, manual];
    assert!(super::normalize_priorities("anthropic", &mut entries));
    assert_eq!(entries[1].priority, 0);
    assert_eq!(entries[0].priority, 1);
    assert!(!super::normalize_priorities("openrouter", &mut entries));
}
