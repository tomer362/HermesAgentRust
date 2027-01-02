use std::sync::Arc;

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

fn pool_for(dir: &tempfile::TempDir, provider: &str, keys: &[&str]) -> Pool {
    let mut pool =
        Pool::load_with_env(dir.path(), provider, Strategy::FillFirst, &|_| None).unwrap();
    for (index, key) in keys.iter().enumerate() {
        pool.add(Credential::api_key(
            format!("k{}", index + 1),
            (*key).to_owned(),
            None,
        ))
        .unwrap();
    }
    pool
}

fn write_seed_auth(dir: &tempfile::TempDir, document: Value) {
    std::fs::write(auth_path(dir.path()), document.to_string()).unwrap();
}

#[test]
fn load_seeds_env_keys_numbered_siblings_base_url_and_source() {
    let dir = tempfile::tempdir().unwrap();
    let env = |name: &str| match name {
        "OPENROUTER_API_KEY" => Some("sk-env-one".to_owned()),
        "OPENROUTER_API_KEY_2" => Some("sk-env-two".to_owned()),
        "OPENROUTER_BASE_URL" => Some("https://openrouter.example/v1/".to_owned()),
        _ => None,
    };
    let pool = Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &env).unwrap();
    assert_eq!(pool.entries().len(), 2);
    assert_eq!(pool.entries()[0].source, "env:OPENROUTER_API_KEY");
    assert_eq!(pool.entries()[0].label, "OPENROUTER_API_KEY");
    assert_eq!(pool.entries()[0].access_token, "sk-env-one");
    assert_eq!(
        pool.entries()[0].base_url.as_deref(),
        Some("https://openrouter.example/v1")
    );
    assert_eq!(pool.entries()[1].source, "env:OPENROUTER_API_KEY_2");
    assert_eq!(pool.entries()[1].access_token, "sk-env-two");
    // The seeded rows were persisted; an empty environment does not delete them.
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(dir.path())).unwrap()).unwrap();
    assert_eq!(
        document["credential_pool"]["openrouter"][0]["source"],
        "env:OPENROUTER_API_KEY"
    );
    let again =
        Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &|_| None).unwrap();
    assert_eq!(again.entries().len(), 2);
}

#[test]
fn load_seeds_kimi_code_base_url_and_respects_suppression() {
    let dir = tempfile::tempdir().unwrap();
    let env = |name: &str| match name {
        "KIMI_API_KEY" => Some("sk-kimi-test".to_owned()),
        _ => None,
    };
    let pool = Pool::load_with_env(dir.path(), "kimi-coding", Strategy::FillFirst, &env).unwrap();
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(
        pool.entries()[0].base_url.as_deref(),
        Some(crate::route_settings::KIMI_CODE_BASE_URL)
    );

    let dir_suppressed = tempfile::tempdir().unwrap();
    write_seed_auth(
        &dir_suppressed,
        json!({"suppressed_sources": {"kimi-coding": ["env:KIMI_API_KEY"]}}),
    );
    let suppressed = Pool::load_with_env(
        dir_suppressed.path(),
        "kimi-coding",
        Strategy::FillFirst,
        &env,
    )
    .unwrap();
    assert!(suppressed.is_empty());
}

#[test]
fn seeding_updates_existing_source_and_clears_rotated_token_state() {
    let dir = tempfile::tempdir().unwrap();
    write_seed_auth(
        &dir,
        json!({
            "credential_pool": {
                "openrouter": [{
                    "id": "abc123", "label": "custom label", "auth_type": "api_key",
                    "priority": 0, "source": "env:OPENROUTER_API_KEY",
                    "access_token": "sk-old", "base_url": "https://old.example/v1",
                    "last_status": "exhausted", "last_error_code": 429,
                    "model_cooldowns": {"m": 9999.0}
                }]
            }
        }),
    );
    let env = |name: &str| (name == "OPENROUTER_API_KEY").then(|| "sk-new".to_owned());
    let pool = Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &env).unwrap();
    assert_eq!(pool.entries().len(), 1);
    let entry = &pool.entries()[0];
    assert_eq!(entry.id, "abc123");
    assert_eq!(entry.label, "custom label");
    assert_eq!(entry.access_token, "sk-new");
    assert_eq!(entry.last_status, None);
    assert_eq!(entry.last_error_code, None);
    assert!(!entry.extra.contains_key("model_cooldowns"));
}

#[test]
fn load_seeds_stored_oauth_singletons_without_duplicating_existing_rows() {
    let dir = tempfile::tempdir().unwrap();
    write_seed_auth(
        &dir,
        json!({"providers": {
            "nous": {
                "access_token": "nous-access",
                "refresh_token": "nous-refresh",
                "inference_base_url": "https://inference.test/v1",
                "portal_base_url": "https://portal.test"
            },
            "xai-oauth": {
                "tokens": {
                    "access_token": "xai-access",
                    "refresh_token": "xai-refresh",
                    "token_type": "Bearer",
                    "expires_in": 3600
                },
                "token_endpoint": "https://auth.xai.test/oauth/token",
                "base_url": "https://api.x.ai/v1",
                "last_refresh": "2026-01-01T00:00:00Z"
            },
            "minimax-oauth": {
                "access_token": "mm-access",
                "refresh_token": "mm-refresh",
                "inference_base_url": "https://api.minimax.io/anthropic",
                "region": "global",
                "label": "mm-label"
            }
        }}),
    );
    let nous = Pool::load_with_env(dir.path(), "nous", Strategy::FillFirst, &|_| None).unwrap();
    assert_eq!(nous.entries().len(), 1);
    assert_eq!(nous.entries()[0].source, "device_code");
    assert_eq!(nous.entries()[0].runtime_key(), "nous-access");
    assert_eq!(
        nous.entries()[0].inference_base_url.as_deref(),
        Some("https://inference.test/v1")
    );

    let xai = Pool::load_with_env(dir.path(), "xai-oauth", Strategy::FillFirst, &|_| None).unwrap();
    assert_eq!(xai.entries().len(), 1);
    assert_eq!(xai.entries()[0].source, "manual:device_code");
    assert_eq!(xai.entries()[0].label, "device_code");
    assert_eq!(xai.entries()[0].runtime_key(), "xai-access");

    let minimax =
        Pool::load_with_env(dir.path(), "minimax-oauth", Strategy::FillFirst, &|_| None).unwrap();
    assert_eq!(minimax.entries().len(), 1);
    assert_eq!(minimax.entries()[0].source, "manual:minimax_oauth");
    assert_eq!(minimax.entries()[0].label, "mm-label");

    // A pool row already holding the singleton token (e.g. from `auth add`) is not duplicated
    // even when its source spelling differs.
    write_seed_auth(
        &dir,
        json!({
            "providers": {
                "xai-oauth": {
                    "tokens": {"access_token": "xai-access", "refresh_token": "xai-refresh"},
                    "token_endpoint": "https://auth.xai.test/oauth/token",
                    "base_url": "https://api.x.ai/v1"
                }
            },
            "credential_pool": {
                "xai-oauth": [{
                    "id": "keep1", "label": "mine", "auth_type": "oauth",
                    "priority": 0, "source": "manual:device_code",
                    "access_token": "xai-access", "refresh_token": "xai-refresh"
                }]
            }
        }),
    );
    let xai = Pool::load_with_env(dir.path(), "xai-oauth", Strategy::FillFirst, &|_| None).unwrap();
    assert_eq!(xai.entries().len(), 1);
    assert_eq!(xai.entries()[0].id, "keep1");
    assert_eq!(xai.entries()[0].label, "mine");
}

#[test]
fn load_seeds_anthropic_claude_code_and_pkce_when_configured() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "model:\n  provider: anthropic\n  default: claude-sonnet-4-6\n",
    )
    .unwrap();
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    std::fs::write(
        claude_dir.join(".credentials.json"),
        json!({"claudeAiOauth": {
            "accessToken": "claude-access",
            "refreshToken": "claude-refresh",
            "expiresAt": 4_102_444_800_000_i64
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".anthropic_oauth.json"),
        json!({"accessToken": "pkce-access", "refreshToken": "pkce-refresh", "expiresAt": 4_102_444_800_000_i64}).to_string(),
    )
    .unwrap();
    let claude_dir_string = claude_dir.display().to_string();
    let env = |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| claude_dir_string.clone());
    let pool = Pool::load_with_env(dir.path(), "anthropic", Strategy::FillFirst, &env).unwrap();
    let sources: Vec<&str> = pool.entries().iter().map(|e| e.source.as_str()).collect();
    assert!(sources.contains(&"claude_code"), "{sources:?}");
    assert!(sources.contains(&"hermes_pkce"), "{sources:?}");
    let claude = pool
        .entries()
        .iter()
        .find(|entry| entry.source == "claude_code")
        .unwrap();
    assert_eq!(claude.auth_type, "oauth");
    assert_eq!(claude.access_token, "claude-access");
    assert_eq!(claude.refresh_token.as_deref(), Some("claude-refresh"));

    // An explicit API-key choice prunes autodiscovered OAuth rows.
    let env_with_key = |name: &str| match name {
        "CLAUDE_CONFIG_DIR" => Some(claude_dir_string.clone()),
        "ANTHROPIC_API_KEY" => Some("sk-ant-api".to_owned()),
        _ => None,
    };
    let api_pool =
        Pool::load_with_env(dir.path(), "anthropic", Strategy::FillFirst, &env_with_key).unwrap();
    assert!(
        api_pool
            .entries()
            .iter()
            .all(|entry| !matches!(entry.source.as_str(), "claude_code" | "hermes_pkce"))
    );
}

#[test]
fn leases_rotate_least_leased_entries_below_and_above_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(&dir, "openrouter", &["a", "b"]);
    let first = pool.acquire_lease(1000.0).unwrap().unwrap();
    let second = pool.acquire_lease(1000.0).unwrap().unwrap();
    assert_eq!(first.credential_id(), pool.entries()[0].id);
    assert_eq!(second.credential_id(), pool.entries()[1].id);
    assert_eq!(pool.active_leases(first.credential_id()), 1);
    // Every entry is at the soft cap: still return the least-leased (tie: priority).
    let third = pool.acquire_lease(1000.0).unwrap().unwrap();
    assert_eq!(third.credential_id(), first.credential_id());
    assert_eq!(pool.active_leases(first.credential_id()), 2);
    drop(second);
    assert_eq!(pool.active_leases(&pool.entries()[1].id), 0);
    drop(third);
    assert_eq!(pool.active_leases(&pool.entries()[0].id), 1);
    drop(first);
    assert_eq!(pool.active_leases(&pool.entries()[0].id), 0);

    pool.set_max_concurrent(2);
    let mut leases = Vec::new();
    for _ in 0..4 {
        leases.push(pool.acquire_lease(1000.0).unwrap().unwrap());
    }
    let id_a = pool.entries()[0].id.clone();
    let id_b = pool.entries()[1].id.clone();
    assert_eq!(pool.active_leases(&id_a), 2);
    assert_eq!(pool.active_leases(&id_b), 2);
    drop(leases);

    let direct = pool.acquire_lease_for(&id_b, 1000.0).unwrap().unwrap();
    assert_eq!(direct.credential_id(), id_b);
    assert_eq!(pool.active_leases(&id_b), 1);
    pool.release_lease(&id_b);
    assert_eq!(pool.active_leases(&id_b), 0);
}

#[test]
fn per_model_cooldown_keeps_credential_for_other_models() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(&dir, "anthropic", &["a", "b"]);
    let first_id = pool.entries()[0].id.clone();
    let failure = classify_failure(
        Some(429),
        &json!({"error": {"type": "rate_limit_error", "message": "Rate limit exceeded"}})
            .to_string(),
        &[],
        Some("anthropic"),
        Some("claude-sonnet-4-6"),
        1000.0,
        &[],
    );
    assert_eq!(failure.failure_reason.as_deref(), Some("rate_limit"));
    assert!(failure.model_scoped);
    let next = pool
        .mark_exhausted_and_rotate(&first_id, &failure, 1000.0)
        .unwrap()
        .unwrap();
    assert_eq!(next.access_token, "b");
    let first = pool.find(&first_id).unwrap();
    assert_eq!(
        first.last_status, None,
        "credential is not benched as a whole"
    );
    assert!(
        first
            .model_cooldown_until(Some("claude-sonnet-4-6"), 1000.0)
            .is_some()
    );
    assert!(
        first
            .model_cooldown_until(Some("claude-opus-4-8"), 1000.0)
            .is_none()
    );
    // The cooled credential stays usable for a sibling model, skipped for the cooled one.
    let for_opus = pool
        .select_for(1000.0, Some("claude-opus-4-8"))
        .unwrap()
        .unwrap();
    assert_eq!(for_opus.access_token, "a");
    let for_sonnet = pool
        .select_for(1000.0, Some("claude-sonnet-4-6"))
        .unwrap()
        .unwrap();
    assert_eq!(for_sonnet.access_token, "b");
    // Once every usable credential is cooled for the model, limit_state reports it.
    let second_id = pool.entries()[1].id.clone();
    pool.mark_exhausted_and_rotate(&second_id, &failure, 1000.0)
        .unwrap();
    match pool.limit_state(&["claude-sonnet-4-6".to_owned()], 1000.0) {
        Some(PoolLimitState::Models { models }) => {
            assert_eq!(models.get("claude-sonnet-4-6"), Some(&4600.0));
        }
        other => panic!("expected model limit state, got {other:?}"),
    }
}

#[test]
fn account_wide_plan_window_and_entitlement_verdicts_pick_the_right_scope() {
    // Account-wide Claude plan window benches the whole credential.
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(&dir, "anthropic", &["a", "b"]);
    let first_id = pool.entries()[0].id.clone();
    let account = classify_failure(
        Some(429),
        &json!({"error": {"message": "usage limit reached"}}).to_string(),
        &[
            (
                "anthropic-ratelimit-unified-status".to_owned(),
                "rejected".to_owned(),
            ),
            (
                "anthropic-ratelimit-unified-representative-claim".to_owned(),
                "five_hour".to_owned(),
            ),
            (
                "anthropic-ratelimit-unified-reset".to_owned(),
                "4600".to_owned(),
            ),
        ],
        Some("anthropic"),
        Some("claude-sonnet-4-6"),
        1000.0,
        &[],
    );
    assert!(!account.model_scoped);
    assert_eq!(account.reset_at, Some(4600.0));
    let next = pool
        .mark_exhausted_and_rotate(&first_id, &account, 1000.0)
        .unwrap()
        .unwrap();
    assert_eq!(next.access_token, "b");
    let marked = pool.find(&first_id).unwrap();
    assert_eq!(marked.last_status.as_deref(), Some(STATUS_EXHAUSTED));
    assert_eq!(marked.last_error_code, Some(429));
    assert_eq!(marked.exhausted_until(false), Some(4600.0));

    // Codex model entitlement benches only that model until an explicit reset (kind recorded).
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(&dir, "openai-codex", &["a", "b"]);
    let first_id = pool.entries()[0].id.clone();
    let entitlement = classify_failure(
        Some(400),
        &json!({"error": {"message": "Model is not supported when using Codex with a ChatGPT account."}}).to_string(),
        &[],
        Some("openai-codex"),
        Some("gpt-5.3-codex-spark"),
        1000.0,
        &[],
    );
    assert_eq!(
        entitlement.failure_reason.as_deref(),
        Some("model_entitlement")
    );
    let next = pool
        .mark_exhausted_and_rotate(&first_id, &entitlement, 1000.0)
        .unwrap()
        .unwrap();
    assert_eq!(next.access_token, "b");
    let first = pool.find(&first_id).unwrap();
    assert_eq!(
        first
            .extra
            .get("model_cooldown_kinds")
            .and_then(|kinds| kinds.get("gpt-5.3-codex-spark"))
            .and_then(Value::as_str),
        Some("entitlement")
    );
    assert_eq!(
        first.model_cooldown_until(Some("gpt-5.3-codex-spark"), 1000.0),
        Some(1000.0 + 365.0 * 24.0 * 60.0 * 60.0)
    );
    // A model-less selection ignores an entitlement bench (the login is healthy).
    assert_eq!(pool.select(1000.0).unwrap().unwrap().access_token, "a");
    assert_eq!(
        pool.select_for(1000.0, Some("gpt-5.3-codex-spark"))
            .unwrap()
            .unwrap()
            .access_token,
        "b"
    );

    // Nous usage-window 402 caps far-out resets at 32 days and stays model-scoped.
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(&dir, "nous", &["a", "b"]);
    let first_id = pool.entries()[0].id.clone();
    let window = classify_failure(
        Some(402),
        &json!({"error": {"code": "usage_window_and_credits_exhausted", "message": "usage limit reached", "reset_at": 9000000}}).to_string(),
        &[],
        Some("nous"),
        Some("hermes-4"),
        1000.0,
        &[],
    );
    assert_eq!(window.failure_reason.as_deref(), Some("usage_window"));
    assert!(window.model_scoped);
    pool.mark_exhausted_and_rotate(&first_id, &window, 1000.0)
        .unwrap();
    let until = pool
        .find(&first_id)
        .unwrap()
        .model_cooldown_until(Some("hermes-4"), 1000.0)
        .unwrap();
    assert_eq!(until, 1000.0 + 32.0 * 24.0 * 60.0 * 60.0);
}

#[tokio::test]
async fn binding_recover_error_classifies_body_redacts_secret_and_records_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let mut pool = pool_for(
        &dir,
        "openrouter",
        &["sk-key-one-secret", "sk-key-two-secret"],
    );
    pool.select(1_000_000.0).unwrap(); // make sure select doesn't matter; load fresh binding next
    let mut binding = Binding::attach(dir.path(), "openrouter").unwrap().unwrap();
    let mut refreshed = false;
    let body = json!({
        "error": {
            "type": "rate_limit_error",
            "code": "rate_limit_exceeded",
            "message": "Rate limit exceeded for sk-key-one-secret; try again in 15 seconds",
            "resets_in_seconds": 20
        }
    })
    .to_string();
    let before = crate::pool::now();
    let key = binding
        .recover_error(
            429,
            Some(&body),
            &[("retry-after".to_owned(), "25".to_owned())],
            Some("openrouter/model"),
            "model HTTP status 429 Too Many Requests",
            &mut refreshed,
        )
        .await;
    assert_eq!(key.as_deref(), Some("sk-key-two-secret"));
    let stored =
        Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &|_| None).unwrap();
    let failed = stored
        .entries()
        .iter()
        .find(|entry| entry.access_token == "sk-key-one-secret")
        .unwrap();
    assert_eq!(failed.last_status.as_deref(), Some(STATUS_EXHAUSTED));
    assert_eq!(failed.last_error_code, Some(429));
    assert_eq!(
        failed.extra.get("failure_reason").and_then(Value::as_str),
        Some("rate_limit")
    );
    assert_eq!(
        failed.last_error_reason.as_deref(),
        Some("rate_limit_exceeded")
    );
    let message = failed.last_error_message.as_deref().unwrap();
    assert!(message.contains("***"), "{message}");
    assert!(!message.contains("sk-key-one-secret"), "{message}");
    let reset_at = failed.last_error_reset_at.unwrap();
    let after = crate::pool::now();
    assert!(
        reset_at >= before + 19.0 && reset_at <= after + 21.0,
        "body resets_in_seconds wins: {reset_at} not in [{}, {}]",
        before + 19.0,
        after + 21.0
    );

    // Provider-scoped upstream rate limit (OpenCode Go) does not bench the key.
    let dir = tempfile::tempdir().unwrap();
    pool_for(&dir, "opencode-go", &["a", "b"]);
    let mut binding = Binding::attach(dir.path(), "opencode-go").unwrap().unwrap();
    let mut refreshed = false;
    let recovered = binding
        .recover_error(
            429,
            Some("{\"error\":{\"message\":\"Upstream request failed\"}}"),
            &[],
            Some("glm-5"),
            "model HTTP status 429",
            &mut refreshed,
        )
        .await;
    assert!(recovered.is_none());
    let stored =
        Pool::load_with_env(dir.path(), "opencode-go", Strategy::FillFirst, &|_| None).unwrap();
    assert!(
        stored
            .entries()
            .iter()
            .all(|entry| entry.last_status.is_none())
    );
}

struct RecordingClassificationHook {
    seen: std::sync::Mutex<Vec<Value>>,
    verdict: Option<Value>,
}

#[async_trait::async_trait]
impl ErrorClassificationHook for RecordingClassificationHook {
    async fn classify(&self, payload: Value) -> Option<Value> {
        self.seen.lock().unwrap().push(payload);
        self.verdict.clone()
    }
}

#[tokio::test]
async fn binding_consults_plugin_error_classification_before_builtin() {
    let dir = tempfile::tempdir().unwrap();
    pool_for(
        &dir,
        "openrouter",
        &["sk-key-one-secret", "sk-key-two-secret"],
    );
    let hook = Arc::new(RecordingClassificationHook {
        seen: std::sync::Mutex::new(Vec::new()),
        verdict: Some(json!({
            "reason": "billing",
            "message": "plugin classified as billing",
            "retryable": false,
            "should_rotate_credential": true,
        })),
    });
    let mut binding = Binding::attach(dir.path(), "openrouter")
        .unwrap()
        .unwrap()
        .with_error_classification_hook(
            Some(Arc::clone(&hook) as Arc<dyn ErrorClassificationHook>),
        );
    let mut refreshed = false;
    let body = json!({
        "error": {
            "type": "rate_limit_error",
            "code": "rate_limit_exceeded",
            "message": "Rate limit exceeded for sk-key-one-secret"
        }
    })
    .to_string();
    let key = binding
        .recover_error(
            429,
            Some(&body),
            &[],
            Some("openrouter/model"),
            "model HTTP status 429",
            &mut refreshed,
        )
        .await;
    assert_eq!(key.as_deref(), Some("sk-key-two-secret"));
    let seen = hook.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["provider"], "openrouter");
    assert_eq!(seen[0]["model"], "openrouter/model");
    assert_eq!(seen[0]["status_code"], 429);
    assert_eq!(seen[0]["error_type"], "rate_limit_error");
    assert_eq!(seen[0]["error_code"], "rate_limit_exceeded");
    assert_eq!(seen[0]["error_body"]["error"]["type"], "rate_limit_error");
    let stored =
        Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &|_| None).unwrap();
    let failed = stored
        .entries()
        .iter()
        .find(|entry| entry.access_token == "sk-key-one-secret")
        .unwrap();
    assert_eq!(
        failed.extra.get("failure_reason").and_then(Value::as_str),
        Some("billing")
    );
    assert_eq!(
        failed.last_error_message.as_deref(),
        Some("plugin classified as billing")
    );
}

#[tokio::test]
async fn binding_ignores_invalid_plugin_classification_and_uses_builtin() {
    let dir = tempfile::tempdir().unwrap();
    pool_for(
        &dir,
        "openrouter",
        &["sk-key-one-secret", "sk-key-two-secret"],
    );
    let hook = Arc::new(RecordingClassificationHook {
        seen: std::sync::Mutex::new(Vec::new()),
        verdict: Some(json!({"reason": "not-a-real-reason"})),
    });
    let mut binding = Binding::attach(dir.path(), "openrouter")
        .unwrap()
        .unwrap()
        .with_error_classification_hook(Some(hook as Arc<dyn ErrorClassificationHook>));
    let mut refreshed = false;
    let body = json!({"error": {"message": "Rate limit exceeded"}}).to_string();
    let key = binding
        .recover_error(429, Some(&body), &[], Some("m"), "429", &mut refreshed)
        .await;
    assert_eq!(key.as_deref(), Some("sk-key-two-secret"));
    let stored =
        Pool::load_with_env(dir.path(), "openrouter", Strategy::FillFirst, &|_| None).unwrap();
    let failed = stored
        .entries()
        .iter()
        .find(|entry| entry.access_token == "sk-key-one-secret")
        .unwrap();
    assert_eq!(
        failed.extra.get("failure_reason").and_then(Value::as_str),
        Some("rate_limit")
    );
}

fn jwt_with_claims(claims: Value) -> String {
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!(
        "{}.{}.sig",
        engine.encode(r#"{"alg":"RS256"}"#),
        engine.encode(claims.to_string())
    )
}

#[test]
fn nous_runtime_key_prefers_usable_invoke_jwt_and_falls_back_when_expired() {
    let future = crate::pool::now() + 3600.0;
    let expired = crate::pool::now() - 3600.0;
    let usable = jwt_with_claims(json!({
        "scope": "inference:invoke",
        "exp": future,
        "iat": crate::pool::now()
    }));
    let mut credential = Credential::api_key("nous".into(), "plain-access".into(), None);
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.extra.insert("provider".into(), json!("nous"));
    credential.agent_key = Some(usable.clone());
    assert_eq!(credential.runtime_key(), usable);

    let stale = jwt_with_claims(json!({
        "scope": "inference:invoke",
        "exp": expired,
        "iat": expired - 3600.0
    }));
    credential.agent_key = Some(stale);
    assert_eq!(credential.runtime_key(), "plain-access");

    let no_scope = jwt_with_claims(json!({"scope": "openid", "exp": future}));
    credential.agent_key = Some(no_scope);
    assert_eq!(credential.runtime_key(), "plain-access");

    // A Nous JWT access token past expiry is unusable rather than returned as the key.
    credential.agent_key = None;
    credential.access_token = jwt_with_claims(json!({
        "scope": "inference:invoke",
        "exp": expired,
        "iat": expired - 3600.0
    }));
    assert_eq!(credential.runtime_key(), "");
}

#[test]
fn nous_state_round_trips_agent_key_metadata() {
    let state = json!({
        "access_token": "access-jwt",
        "refresh_token": "refresh",
        "inference_base_url": "https://inference.test/v1",
        "portal_base_url": "https://portal.test",
        "scope": "inference:invoke",
        "expires_at": "2099-01-01T00:00:00+00:00",
        "obtained_at": "2026-01-01T00:00:00+00:00",
        "agent_key": "agent-jwt",
        "agent_key_expires_at": "2099-01-01T00:00:00+00:00",
        "agent_key_obtained_at": "2026-01-01T00:00:00+00:00",
        "agent_key_expires_in": 3600,
        "agent_key_reused": false
    });
    let credential = crate::oauth::nous::credential_from_state(&state).unwrap();
    assert_eq!(credential.agent_key.as_deref(), Some("agent-jwt"));
    assert_eq!(
        credential
            .extra
            .get("agent_key_expires_at")
            .and_then(Value::as_str),
        Some("2099-01-01T00:00:00+00:00")
    );
    let rebuilt = crate::oauth::nous::provider_state_from_credential(&credential);
    assert_eq!(rebuilt["agent_key"], "agent-jwt");
    assert_eq!(rebuilt["agent_key_expires_at"], "2099-01-01T00:00:00+00:00");
    assert_eq!(
        rebuilt["agent_key_obtained_at"],
        "2026-01-01T00:00:00+00:00"
    );
}

#[test]
fn borrowing_profile_reads_root_pool_and_writes_through_update_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("forge");
    let sibling = root.join("profiles").join("atlas");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(
        auth_path(root),
        json!({
            "version": 1,
            "providers": {},
            "credential_pool": {
                "anthropic": [{
                    "id": "shared",
                    "label": "team-grant",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual:hermes_pkce",
                    "access_token": "sk-ant-oat01-AT0",
                    "refresh_token": "sk-ant-ort-RT0",
                    "expires_at_ms": 4_102_444_800_000_i64
                }]
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut pool = Pool::load(&profile, "anthropic", Strategy::FillFirst).unwrap();
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(pool.entries()[0].id, "shared");
    assert!(
        !auth_path(&profile).exists(),
        "borrow must not materialize a copy"
    );
    let picked = pool.select(1000.0).unwrap().unwrap();
    assert_eq!(picked.id, "shared");
    assert!(!auth_path(&profile).exists());
    let root_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(root)).unwrap()).unwrap();
    assert_eq!(
        root_doc["credential_pool"]["anthropic"][0]["request_count"],
        1
    );

    // A sibling sees root's updated row through the same fallback.
    let sibling_pool = Pool::load(&sibling, "anthropic", Strategy::FillFirst).unwrap();
    assert_eq!(sibling_pool.entries()[0].request_count, 1);
    assert!(!auth_path(&sibling).exists());

    // A profile `auth add` owns only the row it adds; root's borrowed row is never copied.
    let fresh = root.join("profiles").join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    let mut borrowed = Pool::load(&fresh, "anthropic", Strategy::FillFirst).unwrap();
    assert_eq!(borrowed.entries().len(), 1);
    borrowed
        .add(Credential {
            id: "mine01".to_owned(),
            label: "mine".to_owned(),
            auth_type: AUTH_TYPE_OAUTH.to_owned(),
            priority: 0,
            source: "manual:hermes_pkce".to_owned(),
            access_token: "sk-ant-oat01-MINE".to_owned(),
            refresh_token: Some("rt-mine".to_owned()),
            last_status: None,
            last_status_at: None,
            last_error_code: None,
            last_error_reason: None,
            last_error_message: None,
            last_error_reset_at: None,
            base_url: Some("https://api.anthropic.com".to_owned()),
            expires_at: None,
            last_refresh: None,
            inference_base_url: None,
            agent_key: None,
            request_count: 0,
            extra: serde_json::Map::new(),
        })
        .unwrap();
    let profile_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(&fresh)).unwrap()).unwrap();
    let rows = profile_doc["credential_pool"]["anthropic"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "mine01");
    let reloaded = Pool::load(&fresh, "anthropic", Strategy::FillFirst).unwrap();
    assert_eq!(reloaded.entries().len(), 1);
    assert_eq!(reloaded.entries()[0].id, "mine01");
}

#[test]
fn heal_consolidates_fresher_profile_fork_and_strips_the_profile_copy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("forge");
    std::fs::create_dir_all(&profile).unwrap();
    let make_store = |refresh: &str, last_refresh: &str, expires: i64| {
        json!({
            "version": 1,
            "providers": {},
            "credential_pool": {
                "anthropic": [{
                    "id": "shared",
                    "label": "team-grant",
                    "auth_type": "oauth",
                    "priority": 0,
                    "source": "manual:hermes_pkce",
                    "access_token": format!("sk-ant-oat01-{refresh}"),
                    "refresh_token": refresh,
                    "last_refresh": last_refresh,
                    "expires_at_ms": expires,
                    "last_status": "exhausted",
                    "last_error_code": 429
                }],
                "openai": [{
                    "id": "static",
                    "auth_type": "api_key",
                    "priority": 0,
                    "source": "manual",
                    "access_token": "sk-static-key"
                }]
            }
        })
    };
    std::fs::write(
        auth_path(root),
        make_store(
            "sk-ant-ort-RT0",
            "2026-01-01T00:00:00Z",
            4_102_444_800_000_i64,
        )
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        auth_path(&profile),
        make_store(
            "sk-ant-ort-RT1",
            "2026-02-01T00:00:00Z",
            4_102_444_700_000_i64,
        )
        .to_string(),
    )
    .unwrap();

    let summary = heal_forked_single_use_grants(&profile, "anthropic").expect("healed");
    assert_eq!(summary["adopted"], json!(true));
    assert_eq!(summary["stripped_ids"], json!(["shared"]));
    let root_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(root)).unwrap()).unwrap();
    assert_eq!(
        root_doc["credential_pool"]["anthropic"][0]["refresh_token"],
        "sk-ant-ort-RT1"
    );
    assert!(
        root_doc["credential_pool"]["anthropic"][0]
            .get("last_status")
            .is_none()
    );
    let profile_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(&profile)).unwrap()).unwrap();
    assert!(profile_doc["credential_pool"].get("anthropic").is_none());
    assert_eq!(
        profile_doc["credential_pool"]["openai"][0]["access_token"], "sk-static-key",
        "API-key rows are not touched"
    );
    assert!(heal_forked_single_use_grants(&profile, "anthropic").is_none());

    // The profile now borrows root's healed row.
    let pool = Pool::load(&profile, "anthropic", Strategy::FillFirst).unwrap();
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(
        pool.entries()[0].refresh_token.as_deref(),
        Some("sk-ant-ort-RT1")
    );
}

#[test]
fn heal_keeps_issue_time_order_provider_blocks_and_independent_grants() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("kid");
    std::fs::create_dir_all(&profile).unwrap();
    // Root's pair was issued earlier but expires later; profile's later rotation has a shorter TTL.
    std::fs::write(
        auth_path(root),
        json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {"access_token": "at-old", "refresh_token": "rt-old"},
                    "last_refresh": "2026-01-01T00:00:00Z"
                }
            },
            "credential_pool": {
                "openai-codex": [{
                    "id": "shared-id", "auth_type": "oauth", "priority": 0,
                    "source": "device_code", "access_token": "at-old",
                    "refresh_token": "rt-old", "last_refresh": "2026-01-01T00:00:00Z",
                    "expires_at_ms": 4_102_444_800_000_i64
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        auth_path(&profile),
        json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {"access_token": "at-new", "refresh_token": "rt-new"},
                    "last_refresh": "2026-02-01T00:00:00Z"
                }
            },
            "credential_pool": {
                "openai-codex": [
                    {
                        "id": "independent", "auth_type": "oauth", "priority": 0,
                        "source": "manual:device_code", "access_token": "at-other",
                        "refresh_token": "rt-other", "last_refresh": "2026-03-01T00:00:00Z"
                    },
                    {
                        "id": "shared-id", "auth_type": "oauth", "priority": 1,
                        "source": "device_code", "access_token": "at-new",
                        "refresh_token": "rt-new", "last_refresh": "2026-02-01T00:00:00Z",
                        "expires_at_ms": 4_102_444_700_000_i64
                    }
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let summary = heal_forked_single_use_grants(&profile, "openai-codex").expect("healed");
    assert_eq!(summary["adopted"], json!(true));
    assert_eq!(summary["stripped_ids"], json!(["shared-id"]));
    assert_eq!(summary["providers_block"], json!(true));
    let root_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(root)).unwrap()).unwrap();
    assert_eq!(
        root_doc["credential_pool"]["openai-codex"][0]["refresh_token"],
        "rt-new"
    );
    assert_eq!(
        root_doc["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "rt-new"
    );
    let profile_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(&profile)).unwrap()).unwrap();
    let rows = profile_doc["credential_pool"]["openai-codex"]
        .as_array()
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "independent");
    assert!(profile_doc["providers"].get("openai-codex").is_none());

    // A profile whose pool row has no root counterpart keeps its independent grant.
    let independent = root.join("profiles").join("independent");
    std::fs::create_dir_all(&independent).unwrap();
    std::fs::write(
        auth_path(&independent),
        json!({
            "version": 1,
            "credential_pool": {
                "openai-codex": [{
                    "id": "only-mine", "auth_type": "oauth", "priority": 0,
                    "source": "manual:device_code", "access_token": "at-mine",
                    "refresh_token": "rt-mine"
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(heal_forked_single_use_grants(&independent, "openai-codex").is_none());
    let kept: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(&independent)).unwrap()).unwrap();
    assert_eq!(
        kept["credential_pool"]["openai-codex"][0]["refresh_token"],
        "rt-mine"
    );
}

#[test]
fn heal_strips_profile_pkce_singleton_and_syncs_root_singleton() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("kid");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        auth_path(root),
        json!({
            "version": 1,
            "credential_pool": {
                "anthropic": [{
                    "id": "pkce1", "auth_type": "oauth", "priority": 0,
                    "source": "hermes_pkce", "access_token": "sk-ant-oat01-AT0",
                    "refresh_token": "sk-ant-ort-RT0",
                    "last_refresh": "2026-01-01T00:00:00Z",
                    "expires_at_ms": 4_102_444_800_000_i64
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join(".anthropic_oauth.json"),
        json!({
            "accessToken": "sk-ant-oat01-AT0",
            "refreshToken": "sk-ant-ort-RT0",
            "expiresAt": 4_102_444_800_000_i64
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        auth_path(&profile),
        json!({
            "version": 1,
            "credential_pool": {
                "anthropic": [{
                    "id": "pkce1", "auth_type": "oauth", "priority": 0,
                    "source": "hermes_pkce", "access_token": "sk-ant-oat01-AT1",
                    "refresh_token": "sk-ant-ort-RT1",
                    "last_refresh": "2026-02-01T00:00:00Z",
                    "expires_at_ms": 4_102_444_900_000_i64
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        profile.join(".anthropic_oauth.json"),
        json!({
            "accessToken": "sk-ant-oat01-AT1",
            "refreshToken": "sk-ant-ort-RT1",
            "expiresAt": 4_102_444_900_000_i64
        })
        .to_string(),
    )
    .unwrap();
    let summary = heal_forked_single_use_grants(&profile, "anthropic").expect("healed");
    assert_eq!(summary["adopted"], json!(true));
    assert_eq!(summary["files"], json!([".anthropic_oauth.json"]));
    assert!(!profile.join(".anthropic_oauth.json").exists());
    let root_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(root)).unwrap()).unwrap();
    assert_eq!(
        root_doc["credential_pool"]["anthropic"][0]["refresh_token"],
        "sk-ant-ort-RT1"
    );
    let root_singleton: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".anthropic_oauth.json")).unwrap())
            .unwrap();
    assert_eq!(root_singleton["refreshToken"], "sk-ant-ort-RT1");
    let profile_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(auth_path(&profile)).unwrap()).unwrap();
    assert!(profile_doc["credential_pool"].get("anthropic").is_none());
}

#[tokio::test]
async fn binding_adopts_peer_rotation_and_drops_removed_rows_without_refreshing() {
    let dir = tempfile::tempdir().unwrap();
    let old = json!({
        "version": 1,
        "credential_pool": {
            "openrouter": [{
                "id": "c1",
                "label": "main",
                "auth_type": "oauth",
                "priority": 0,
                "source": "manual",
                "access_token": "old-token",
                "refresh_token": "old-refresh",
                "expires_at": "2000-01-01T00:00:00+00:00"
            }]
        }
    });
    std::fs::write(auth_path(dir.path()), old.to_string()).unwrap();
    let mut binding = Binding::attach(dir.path(), "openrouter").unwrap().unwrap();
    assert_eq!(binding.key(), "old-token");
    let rotated = json!({
        "version": 1,
        "credential_pool": {
            "openrouter": [{
                "id": "c1",
                "label": "main",
                "auth_type": "oauth",
                "priority": 0,
                "source": "manual",
                "access_token": "peer-new",
                "refresh_token": "peer-refresh",
                "expires_at": "2099-01-01T00:00:00+00:00"
            }]
        }
    });
    std::fs::write(auth_path(dir.path()), rotated.to_string()).unwrap();
    assert_eq!(binding.ensure_fresh().await.as_deref(), Some("peer-new"));
    assert_eq!(binding.key(), "peer-new");
    assert_eq!(
        binding.credential().refresh_token.as_deref(),
        Some("peer-refresh")
    );

    // Another process removed the row: never renew or write it back.
    std::fs::write(auth_path(dir.path()), json!({"version": 1}).to_string()).unwrap();
    assert!(binding.ensure_fresh().await.is_none());
}

#[test]
fn named_profile_falls_back_to_root_provider_singleton_and_refreshes_into_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("kid");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        auth_path(root),
        json!({
            "version": 1,
            "providers": {
                "openai-codex": {
                    "tokens": {"access_token": "root-at", "refresh_token": "root-rt"},
                    "last_refresh": "2026-01-01T00:00:00Z"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut pool = Pool::load(&profile, "openai-codex", Strategy::FillFirst).unwrap();
    assert_eq!(pool.entries().len(), 1);
    let entry = &pool.entries()[0];
    assert_eq!(entry.access_token, "root-at");
    assert_eq!(entry.refresh_token.as_deref(), Some("root-rt"));
    assert_eq!(entry.source, "device_code");
    assert!(
        !auth_path(&profile).exists(),
        "borrow must not materialize a copy"
    );
    assert_eq!(pool.auth_write_root(), root);
    // Selecting a borrowed singleton keeps root untouched but does not materialize profile rows.
    let entry_id = entry.id.clone();
    assert_eq!(pool.select(1000.0).unwrap().unwrap().id, entry_id);
    assert!(!auth_path(&profile).exists());

    // A profile auth add owns only its own row and never copies root's refresh token.
    pool.add(Credential {
        id: "mine01".to_owned(),
        label: "mine".to_owned(),
        auth_type: AUTH_TYPE_OAUTH.to_owned(),
        priority: 0,
        source: "manual:device_code".to_owned(),
        access_token: "at-mine".to_owned(),
        refresh_token: Some("rt-mine".to_owned()),
        last_status: None,
        last_status_at: None,
        last_error_code: None,
        last_error_reason: None,
        last_error_message: None,
        last_error_reset_at: None,
        base_url: None,
        expires_at: None,
        last_refresh: None,
        inference_base_url: None,
        agent_key: None,
        request_count: 0,
        extra: serde_json::Map::new(),
    })
    .unwrap();
    let profile_text = std::fs::read_to_string(auth_path(&profile)).unwrap();
    assert!(!profile_text.contains("root-rt"), "{profile_text}");
    assert!(profile_text.contains("mine01"), "{profile_text}");
}

#[test]
fn borrowed_root_anthropic_singleton_refresh_writes_through_at_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile = root.join("profiles").join("kid");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "auth:\n  adopt_external_logins: false\n",
    )
    .unwrap();
    std::fs::write(
        auth_path(root),
        json!({"version": 1, "active_provider": "anthropic"}).to_string(),
    )
    .unwrap();
    std::fs::write(
        root.join(".anthropic_oauth.json"),
        json!({
            "accessToken": "sk-ant-oat01-OLD",
            "refreshToken": "sk-ant-ort-OLD",
            "expiresAt": 4_102_444_800_000_i64
        })
        .to_string(),
    )
    .unwrap();
    let no_claude = root.join("no-claude-config").to_string_lossy().into_owned();
    let pool = Pool::load_with_env(&profile, "anthropic", Strategy::FillFirst, &|name| {
        (name == "CLAUDE_CONFIG_DIR").then(|| no_claude.clone())
    })
    .unwrap();
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(pool.entries()[0].source, "hermes_pkce");
    assert_eq!(
        pool.entries()[0].refresh_token.as_deref(),
        Some("sk-ant-ort-OLD")
    );
    assert_eq!(pool.auth_write_root(), root);
    assert!(!profile.join(".anthropic_oauth.json").exists());
    let previous = pool.entries()[0].clone();
    let mut updated = previous.clone();
    updated.access_token = "sk-ant-oat01-NEW".to_owned();
    updated.refresh_token = Some("sk-ant-ort-NEW".to_owned());
    crate::oauth::persist_refreshed(&pool.auth_write_root(), &previous, &updated).unwrap();
    let root_singleton: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".anthropic_oauth.json")).unwrap())
            .unwrap();
    assert_eq!(root_singleton["accessToken"], "sk-ant-oat01-NEW");
    assert_eq!(root_singleton["refreshToken"], "sk-ant-ort-NEW");
    assert!(!profile.join(".anthropic_oauth.json").exists());
}
