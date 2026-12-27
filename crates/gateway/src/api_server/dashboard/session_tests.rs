//! Loopback HTTP + SQLite tests for dashboard session depth endpoints.

use std::sync::Arc;

use axum::http::{StatusCode, header};
use rusqlite::params;
use serde_json::{Value, json};

use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};

fn client() -> reqwest::Client {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        axum::http::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

async fn body(response: reqwest::Response) -> (StatusCode, Value) {
    let status = response.status();
    let value = response.json::<Value>().await.unwrap_or_else(|_| json!({}));
    (status, value)
}

fn seed(root: &std::path::Path, id: &str, source: &str, title: &str, ended: bool) {
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO session_metadata(session_id, source, title, started_at, ended_at, end_reason, message_count, archived, pinned, hidden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, 0)",
            params![
                id,
                source,
                title,
                100.0,
                ended.then_some(110.0),
                ended.then_some("complete"),
            ],
        )
        .unwrap();
}

#[tokio::test]
async fn dashboard_session_depth_endpoints_require_auth_and_preserve_listing_filters() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let anonymous = no_redirect_client();
    let (status, _) = body(
        anonymous
            .get(format!("{base}/api/sessions/search?q=x"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = body(
        anonymous
            .get(format!("{base}/api/sessions/a/timeline"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let client = client();
    let _ = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "list-cli", "source": "cli", "title": "CLI Chat"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let _ = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "list-cron", "source": "cron", "title": "Cron Job"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let _ = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "list-sub", "source": "subagent"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    seed(&root, "list-root", "cli", "Root", true);
    seed(&root, "list-tip", "cli", "Tip", false);
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute_batch(
            "UPDATE session_metadata SET cwd='/work/project', pinned=1 WHERE session_id='list-cli';\n\
             UPDATE session_metadata SET archived=1 WHERE session_id='list-cron';\n\
             UPDATE session_metadata SET end_reason='compression' WHERE session_id='list-root';\n\
             UPDATE session_metadata SET parent_session_id='list-root' WHERE session_id='list-tip';\n\
             UPDATE session_metadata SET cwd='/work/project' WHERE session_id='list-tip';\n\
             UPDATE session_metadata SET model_config='{\"_delegate_from\":\"list-tip\"}' WHERE session_id='list-sub';",
        )
        .unwrap();

    let (status, listing) = body(
        client
            .get(format!("{base}/api/sessions?limit=50&order=recent"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let ids: Vec<&str> = listing["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert!(ids.contains(&"list-tip"), "{ids:?}");
    assert!(
        !ids.contains(&"list-root"),
        "compression ancestors collapse"
    );
    assert!(
        !ids.contains(&"list-sub"),
        "delegate/subagent children hidden"
    );
    assert!(listing["storage"].is_object());
    assert_eq!(listing["object"], "list");

    let (status, filtered) = body(
        client
            .get(format!(
                "{base}/api/sessions?limit=50&cwd_prefix=%2Fwork&sources=cli&exclude_sources=cron&archived=exclude&pinned=1"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    let ids: Vec<&str> = filtered["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids, vec!["list-cli"]);

    let (status, subagents) = body(
        client
            .get(format!(
                "{base}/api/sessions?limit=50&include_subagents=1&include_children=1&archived=include"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{subagents}");
    assert!(
        subagents["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "list-sub")
    );

    let (status, empty) = body(
        client
            .get(format!("{base}/api/sessions?limit=50&source=subagent"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{empty}");

    // Corrupt store reports the structured 503 instead of an empty page.
    let (_corrupt_dir, corrupt_root) = test_root();
    std::fs::write(
        corrupt_root.join("sessions.sqlite3"),
        b"not a sqlite database",
    )
    .unwrap();
    let corrupt_state = test_state(&corrupt_root, dashboard(None), Arc::new(ScriptedRunner));
    let (corrupt_base, _corrupt_server) = spawn_gateway(corrupt_state).await;
    let (status, corrupt) = body(
        client
            .get(format!("{corrupt_base}/api/sessions"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{corrupt}");
    assert_eq!(corrupt["detail"]["error"], "state_db_corrupt");
}

#[tokio::test]
async fn dashboard_session_import_search_timeline_receipts_and_maintenance() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();

    // Invalid import is 400 with structured per-entry errors even without identity.
    let (status, invalid) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&json!({"sessions": [{"source": "cli", "messages": []}]}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
    assert_eq!(invalid["detail"]["errors"][0]["index"], 0);

    // Valid import requires a receipt identity and replays exactly.
    let steer_content = format!(
        "{}\nfocus on the parser bug\n{}",
        hermes_runtime::STEER_MARKER_OPEN,
        hermes_runtime::STEER_MARKER_CLOSE
    );
    let import_body = json!({
        "request_id": "import-1",
        "expected_revision": 0,
        "sessions": [{
            "id": "imported",
            "source": "cli",
            "title": "Building the Modpack Server",
            "model": "claude",
            "started_at": 100.0,
            "ended_at": 110.0,
            "end_reason": "complete",
            "messages": [
                {"role": "user", "content": "First ask", "timestamp": 101.0},
                {"role": "assistant", "content": "answer", "timestamp": 102.0},
                {"role": "user", "content": "[System: recovery scaffold]", "timestamp": 103.0},
                {"role": "user", "content": "handoff\n--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---\nlive ask", "_compressed_summary": true, "display_kind": "hidden", "timestamp": 104.0},
                {"role": "assistant", "content": "working", "timestamp": 105.0, "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "tool_search", "arguments": "{\"queries\":[\"github\"]}"}}
                ]},
                {"role": "user", "content": steer_content, "display_kind": "steer", "timestamp": 106.0},
                {"role": "user", "content": "second ask", "timestamp": 108.0},
                {"role": "user", "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ], "timestamp": 107.0}
            ]
        }]
    });
    let (status, imported) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&import_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(imported["imported"], 1);
    assert_eq!(imported["skipped"], 0);
    assert_eq!(imported["revision"], 1);
    let (status, replay) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&import_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, imported);
    let (_, detail_check) = body(
        client
            .get(format!("{base}/api/sessions/imported"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        detail_check["title"], "Building the Modpack Server",
        "{detail_check}"
    );

    let (status, duplicate) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&json!({
                "request_id": "import-2",
                "expected_revision": 1,
                "sessions": import_body["sessions"],
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{duplicate}");
    assert_eq!(duplicate["skipped_ids"], json!(["imported"]));

    let (status, snapshot) = body(
        client
            .get(format!("{base}/api/sessions/imported/mutation-snapshot"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        snapshot,
        json!({"session_id": "imported", "exists": true, "runtime_revision": 1, "runtime_generation": 0})
    );
    let (_, absent) = body(
        client
            .get(format!("{base}/api/sessions/new-import/mutation-snapshot"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        absent,
        json!({"session_id": "new-import", "exists": false, "runtime_revision": 0, "runtime_generation": null})
    );

    // Revision-fenced patch, exact replay, stale conflict and legacy identityless write.
    let patch_body = json!({
        "request_id": "patch-1",
        "expected_revision": 1,
        "title": "Renamed Modpack Server",
        "pinned": true,
    });
    let (status, patched) = body(
        client
            .patch(format!("{base}/api/sessions/imported"))
            .json(&patch_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["session"]["title"], "Renamed Modpack Server");
    assert_eq!(patched["revision"], 2);
    let (status, patched_replay) = body(
        client
            .patch(format!("{base}/api/sessions/imported"))
            .json(&patch_body)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(patched_replay, patched);
    let (status, conflict) = body(
        client
            .patch(format!("{base}/api/sessions/imported"))
            .json(&json!({"request_id": "patch-2", "expected_revision": 1, "archived": true}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["detail"], "revision_conflict");
    let (status, legacy) = body(
        client
            .patch(format!("{base}/api/sessions/imported"))
            .json(&json!({"archived": true}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(legacy["session"]["archived"], true);
    let (status, partial) = body(
        client
            .patch(format!("{base}/api/sessions/imported"))
            .json(&json!({"request_id": "partial"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(partial["detail"], "mutation_identity_required");

    // Search merges id/content/title lanes and honors source filters.
    let (status, search_title) = body(
        client
            .get(format!("{base}/api/sessions/search?q=Modpack"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{search_title}");
    assert_eq!(
        search_title["results"][0]["session_id"], "imported",
        "{search_title}"
    );
    assert_eq!(
        search_title["results"][0]["title"],
        "Renamed Modpack Server"
    );
    let (status, search_id) = body(
        client
            .get(format!("{base}/api/sessions/search?q=imported"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search_id["results"][0]["session_id"], "imported");
    assert_eq!(search_id["results"][0]["role"], Value::Null);
    let (status, search_excluded) = body(
        client
            .get(format!(
                "{base}/api/sessions/search?q=Modpack&exclude_sources=cli"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search_excluded["results"], json!([]));

    // Timeline skips scaffold rows, projects compaction/steer prompts and keeps pagination.
    let (status, timeline) = body(
        client
            .get(format!("{base}/api/sessions/imported/timeline?limit=2"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{timeline}");
    let previews: Vec<&str> = timeline["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["preview"].as_str())
        .collect();
    assert_eq!(previews, vec!["First ask", "live ask"]);
    assert_eq!(timeline["pagination"]["total"], 4);
    assert_eq!(timeline["pagination"]["has_more"], true);
    let cursor = timeline["pagination"]["next_cursor"].as_i64().unwrap();
    let (status, second_page) = body(
        client
            .get(format!(
                "{base}/api/sessions/imported/timeline?limit=2&after_row_id={cursor}"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second_page}");
    assert_eq!(second_page["entries"][0]["preview"], "second ask");
    assert_eq!(second_page["pagination"]["has_more"], false);
    let anchor = timeline["entries"][0]["row_id"].as_i64().unwrap();
    let (status, around) = body(
        client
            .get(format!(
                "{base}/api/sessions/imported/messages/around?row_id={anchor}"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{around}");
    assert_eq!(around["messages"][0]["content"], "First ask");
    let (status, _) = body(
        client
            .get(format!(
                "{base}/api/sessions/imported/messages/around?row_id={}",
                anchor + 1
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = body(
        client
            .get(format!("{base}/api/sessions/imported/timeline?limit=501"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Message projection: hidden scaffold stays a hidden row, compaction/steer ship display_content,
    // bridge calls carry tool labels, inline_images=false strips data URIs.
    let (status, messages) = body(
        client
            .get(format!(
                "{base}/api/sessions/imported/messages?limit=100&order=oldest&include_compacted=1"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{messages}");
    let rows = messages["messages"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["display_kind"] == "hidden"));
    assert!(rows.iter().any(|row| row["display_content"] == "live ask"));
    assert!(
        rows.iter()
            .any(|row| row["display_content"] == "focus on the parser bug")
    );
    let tool_row = rows
        .iter()
        .find(|row| row["role"] == "assistant" && row["tool_call_labels"].is_object())
        .expect("tool labels row");
    assert_eq!(
        tool_row["tool_call_labels"]["c1"][0]["app"],
        "Searching tools"
    );
    let stripped = body(
        client
            .get(format!(
                "{base}/api/sessions/imported/messages?limit=100&order=oldest&inline_images=false"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let (_, stripped_body) = stripped;
    let image_row = stripped_body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| {
            row["content"]
                .as_str()
                .is_some_and(|text| text.contains("[image]"))
        })
        .expect("stripped image row");
    assert!(
        !image_row["content"]
            .as_str()
            .unwrap()
            .contains("data:image")
    );

    // Active lease blocks single delete but bulk delete skips it; release then delete succeeds.
    let lease = hermes_sqlite::acquire_session_lease(&root, "imported").unwrap();
    let (status, busy) = body(
        client
            .delete(format!("{base}/api/sessions/imported"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{busy}");
    assert_eq!(busy["detail"], "session_busy");
    let (status, bulk_skipped) = body(
        client
            .post(format!("{base}/api/sessions/bulk-delete"))
            .json(&json!({"ids": ["imported"]}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bulk_skipped["deleted"], 0);
    assert_eq!(bulk_skipped["skipped_active"], json!(["imported"]));
    drop(lease);
    let (status, deleted) = body(
        client
            .delete(format!(
                "{base}/api/sessions/imported?request_id=delete-1&expected_revision=3"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["deleted_ids"], json!(["imported"]));
    let (status, replay_delete) = body(
        client
            .delete(format!(
                "{base}/api/sessions/imported?request_id=delete-1&expected_revision=3"
            ))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay_delete, deleted);
    let (status, absent_delete) = body(
        client
            .delete(format!("{base}/api/sessions/imported"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(absent_delete["already_absent"], true);

    // Bulk delete expands compression chains.
    let chain = json!({
        "request_id": "import-chain",
        "expected_revision": 0,
        "sessions": [
            {"id": "chain-root", "source": "tui", "ended_at": 10.0, "end_reason": "compression", "messages": []},
            {"id": "chain-tip", "source": "tui", "parent_session_id": "chain-root", "started_at": 11.0, "messages": []}
        ]
    });
    let (status, chain_import) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&chain)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{chain_import}");
    let (status, bulk) = body(
        client
            .post(format!("{base}/api/sessions/bulk-delete"))
            .json(&json!({"ids": ["chain-tip", "absent"]}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bulk}");
    assert_eq!(
        bulk,
        json!({"ok": true, "deleted": 1, "skipped_active": []})
    );
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let chain_count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM session_metadata WHERE session_id IN ('chain-root','chain-tip')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(chain_count, 0);

    // Empty count + sweep removes only ended, unarchived, message-less rows.
    let (_, _) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "empty-ended", "source": "cli"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let (_, _) = body(
        client
            .patch(format!("{base}/api/sessions/empty-ended"))
            .json(&json!({"end_reason": "complete"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let (_, _) = body(
        client
            .post(format!("{base}/api/sessions"))
            .json(&json!({"id": "empty-live", "source": "cli"}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    let (_, count) = body(
        client
            .get(format!("{base}/api/sessions/empty/count"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(count["count"], 1);
    let (status, swept) = body(
        client
            .delete(format!("{base}/api/sessions/empty"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(swept, json!({"ok": true, "deleted": 1}));
    let (status, _) = body(
        client
            .get(format!("{base}/api/sessions/empty-live"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Prune dry-run previews matches/open safety guard then the destructive pass removes them.
    seed(&root, "old-ended", "skip-test", "Old ended", true);
    seed(&root, "old-open", "skip-test", "Old open", false);
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET started_at=1, last_activity_at=1, ended_at=2 WHERE session_id='old-ended'",
            [],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET started_at=1, last_activity_at=1 WHERE session_id='old-open'",
            [],
        )
        .unwrap();
    let prune = json!({"older_than_days": 1, "source": "skip-test"});
    let (status, preview) = body(
        client
            .post(format!("{base}/api/sessions/prune"))
            .json(&json!({"older_than_days": 1, "source": "skip-test", "dry_run": true}))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["matched"], 1);
    assert_eq!(preview["skipped_open"], 1);
    assert_eq!(preview["sessions"][0]["id"], "old-ended");
    let (status, removed) = body(
        client
            .post(format!("{base}/api/sessions/prune"))
            .json(&prune)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["removed"], 1);
    assert_eq!(removed["skipped_open"], 1);
    let (status, _) = body(
        client
            .get(format!("{base}/api/sessions/old-ended"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = body(
        client
            .get(format!("{base}/api/sessions/old-open"))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn dashboard_chat_requires_existing_session_and_leaves_no_owner_rows() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    for path in [
        "/api/sessions/missing/chat",
        "/api/sessions/missing/chat/stream",
    ] {
        let (status, error) = body(
            client
                .post(format!("{base}{path}"))
                .json(&json!({"message": "hi"}))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{error}");
        assert_eq!(error["error"]["code"], "session_not_found");
    }
}

#[tokio::test]
async fn session_chat_stream_run_status_is_durable_and_hydrates() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    state.runs.register_session_stream(
        &state.idempotency_scope,
        "run_session_stream",
        "sess-1",
        "tester",
    );
    state.runs.mark_running("run_session_stream");
    let mut fields = serde_json::Map::new();
    fields.insert("session_id".to_owned(), json!("sess-1"));
    fields.insert("output".to_owned(), json!("done"));
    state.runs.finish("run_session_stream", "completed", fields);
    state.runs.interrupt_all().await;

    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let (status_json, session_id): (String, Option<String>) = connection
        .query_row(
            "SELECT status_json, json_extract(status_json, '$.session_id') FROM run_idempotency WHERE run_id='run_session_stream'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let status: Value = serde_json::from_str(&status_json).unwrap();
    assert_eq!(status["status"], "completed");
    assert_eq!(session_id.as_deref(), Some("sess-1"));
    assert_eq!(status["output"], "done");

    // A fresh router hydrates the persisted status through GET /v1/runs/{id}.
    let restarted = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(restarted).await;
    let api_client = reqwest::Client::builder()
        .default_headers({
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                axum::http::HeaderValue::from_static("Bearer synthetic-gateway-key-32-characters"),
            );
            headers
        })
        .build()
        .unwrap();
    let response = api_client
        .get(format!("{base}/v1/runs/run_session_stream"))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["session_id"], "sess-1");
}

#[tokio::test]
async fn session_mutation_authority_epoch_fences_old_receipts() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = client();
    let import = json!({
        "request_id": "epoch-import",
        "expected_revision": 0,
        "sessions": [{"id": "epoch-session", "source": "cli", "title": "Epoch", "messages": []}]
    });
    let (status, imported) = body(
        client
            .post(format!("{base}/api/sessions/import"))
            .json(&import)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(imported["authority_epoch"], 0);
    let patch = json!({
        "request_id": "epoch-patch",
        "expected_revision": 1,
        "title": "Renamed",
    });
    let (status, patched) = body(
        client
            .patch(format!("{base}/api/sessions/epoch-session"))
            .json(&patch)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["authority_epoch"], 0);

    assert_eq!(hermes_sqlite::current_runtime_epoch(&root).unwrap(), None);
    assert_eq!(
        hermes_sqlite::begin_runtime_epoch(&root, "owner-a").unwrap(),
        1
    );
    assert_eq!(
        hermes_sqlite::current_runtime_epoch(&root).unwrap(),
        Some(1)
    );
    let (status, stale) = body(
        client
            .patch(format!("{base}/api/sessions/epoch-session"))
            .json(&patch)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["detail"], "stale_epoch");

    let (status, next) = body(
        client
            .patch(format!("{base}/api/sessions/epoch-session"))
            .json(&json!({
                "request_id": "epoch-patch-2",
                "expected_revision": 2,
                "title": "Renamed After Epoch",
            }))
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{next}");
    assert_eq!(next["authority_epoch"], 1);
    assert_eq!(next["revision"], 3);
    assert_eq!(
        hermes_sqlite::begin_runtime_epoch(&root, "owner-b").unwrap(),
        2
    );
}
