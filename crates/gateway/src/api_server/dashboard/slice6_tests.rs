//! Deterministic loopback tests for dashboard remaining-routers slice 6.
//!
//! Covers files/fs semantic depth (session-bound relative paths, ETag/304 on read-data-url,
//! single-range `/api/fs/download`, charset on managed text downloads, expanded credential store
//! denylist and symlink-chain write refusal, `*.fal.run` media proxy), profile SOUL BOM handling,
//! and cron trigger resume/conflict + ledger/session/output-doc run reconciliation.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{Local, TimeZone};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::{CronOutcome, SqliteCronClaims, SqliteSession};
use serde_json::{Value, json};

use super::managed_files_admin::{MediaFetchResponse, MediaProxyFetcher};
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};

fn admin_client() -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

fn create_sibling_profile(state_root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

#[cfg(unix)]
fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", BASE64.encode(bytes))
}

async fn seed_session_with_cwd(
    root: &Path,
    session_id: &str,
    cwd: &Path,
    source: &str,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    title: Option<&str>,
) {
    let id: SessionId = session_id.parse().unwrap();
    {
        let mut session = SqliteSession::open(root.to_path_buf(), id, false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "seed".to_owned(),
            }])
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE session_metadata SET source = ?1, cwd = ?2, started_at = ?3, ended_at = ?4, \
             title = ?5 WHERE session_id = ?6",
            rusqlite::params![
                source,
                cwd.display().to_string(),
                started_at,
                ended_at,
                title,
                session_id,
            ],
        )
        .unwrap();
}

struct Slice6Media {
    response: MediaFetchResponse,
}

impl MediaProxyFetcher for Slice6Media {
    fn get(&self, _url: &str) -> Result<MediaFetchResponse, String> {
        Ok(self.response.clone())
    }
}

#[tokio::test]
async fn dashboard_fs_session_scope_etag_range_and_sensitive_write_guards() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let root_work = state_root.join("root-work");
    let session_work = state_root.join("session-work");
    let worker_work = state_root.join("worker-work");
    for directory in [&root_work, &session_work, &worker_work] {
        std::fs::create_dir_all(directory).unwrap();
    }
    std::fs::write(
        root.join("config.yaml"),
        format!("terminal:\n  cwd: {}\n", root_work.display()),
    )
    .unwrap();
    std::fs::write(
        worker.join("config.yaml"),
        format!("terminal:\n  cwd: {}\n", worker_work.display()),
    )
    .unwrap();
    std::fs::write(root_work.join("note.txt"), "root file\n").unwrap();
    std::fs::write(root_work.join("a b.txt"), "space file\n").unwrap();
    std::fs::write(session_work.join("session-notes.txt"), "session file\n").unwrap();
    std::fs::write(worker_work.join("worker-notes.txt"), "worker file\n").unwrap();

    let session_id = "slice6-session-1";
    seed_session_with_cwd(
        &root,
        session_id,
        &session_work,
        "cli",
        None,
        None,
        Some("file session"),
    )
    .await;
    let worker_session = "slice6-worker-session";
    seed_session_with_cwd(
        &worker,
        worker_session,
        &worker_work,
        "cli",
        None,
        None,
        Some("worker session"),
    )
    .await;

    let managed_dir = tempfile::tempdir().unwrap();
    let managed = managed_dir.path().join("managed");
    std::fs::create_dir_all(&managed).unwrap();
    let dash = dashboard(None);
    dash.set_managed_files_root(Some(managed.clone()));
    dash.set_media_fetcher(Arc::new(Slice6Media {
        response: MediaFetchResponse {
            status: 200,
            content_type: "image/png; charset=binary".to_owned(),
            location: None,
            body: b"\x89PNG\r\n\x1a\nproxy".to_vec(),
        },
    }));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    // Auth gate still applies to the new session-scoped query shapes.
    assert_eq!(
        anonymous
            .get(format!(
                "{base}/api/fs/read-data-url?path=note.txt&session_id={session_id}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Session-bound relative paths resolve against the session's stored cwd.
    let notes: Value = client
        .get(format!(
            "{base}/api/fs/read-text?path=session-notes.txt&session_id={session_id}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(notes["text"], json!("session file\n"));
    assert_eq!(
        client
            .get(format!("{base}/api/fs/read-text?path=session-notes.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let written: Value = client
        .post(format!("{base}/api/fs/write-text"))
        .json(&json!({
            "path": "session-written.txt",
            "content": "via session",
            "session_id": session_id
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(written["ok"], json!(true));
    assert_eq!(
        std::fs::read_to_string(session_work.join("session-written.txt")).unwrap(),
        "via session"
    );
    assert!(!root_work.join("session-written.txt").exists());

    let data: Value = client
        .get(format!(
            "{base}/api/fs/read-data-url?path=session-notes.txt&session_id={session_id}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let encoded = data["dataUrl"].as_str().unwrap().split_once(',').unwrap().1;
    assert_eq!(BASE64.decode(encoded).unwrap(), b"session file\n");
    let download = client
        .get(format!(
            "{base}/api/fs/download?path=session-notes.txt&session_id={session_id}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(download.bytes().await.unwrap().as_ref(), b"session file\n");

    // A sibling profile's session fails closed on this profile's fs routes.
    assert_eq!(
        client
            .get(format!(
                "{base}/api/fs/read-text?path=worker-notes.txt&session_id={worker_session}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for path in [
        format!("{base}/api/fs/read-text?path=note.txt&session_id=ghost"),
        format!("{base}/api/fs/read-data-url?path=note.txt&session_id=ghost"),
        format!("{base}/api/fs/download?path=note.txt&session_id=ghost"),
        format!("{base}/api/fs/read-text?path=note.txt&session_id="),
    ] {
        assert_eq!(
            client.get(&path).send().await.unwrap().status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(
        client
            .post(format!("{base}/api/fs/write-text"))
            .json(&json!({"path": "x.txt", "content": "x", "session_id": "ghost"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/fs/write-text"))
            .json(&json!({"path": "x.txt", "content": "x", "session_id": 7}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // read-data-url exposes Cache-Control + strong ETag, revalidates with 304 (weak tags too).
    let response = client
        .get(format!("{base}/api/fs/read-data-url?path=a%20b.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, no-cache"
    );
    let etag = response
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
    let not_modified = client
        .get(format!("{base}/api/fs/read-data-url?path=a%20b.txt"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(
        not_modified
            .headers()
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap(),
        etag
    );
    assert!(not_modified.bytes().await.unwrap().is_empty());
    let weak = client
        .get(format!("{base}/api/fs/read-data-url?path=a%20b.txt"))
        .header(header::IF_NONE_MATCH, format!("W/{etag}"))
        .send()
        .await
        .unwrap();
    assert_eq!(weak.status(), StatusCode::NOT_MODIFIED);
    std::fs::write(root_work.join("a b.txt"), "changed file\n").unwrap();
    let changed = client
        .get(format!("{base}/api/fs/read-data-url?path=a%20b.txt"))
        .header(header::IF_NONE_MATCH, &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let new_etag = changed
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_etag, etag);

    // `/api/fs/download` serves single byte ranges + HEAD content length and 416 semantics.
    let partial = client
        .get(format!("{base}/api/fs/download?path=note.txt"))
        .header(header::RANGE, "bytes=0-3")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        partial.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-3/10"
    );
    assert_eq!(partial.headers().get(header::CONTENT_LENGTH).unwrap(), "4");
    assert_eq!(
        partial.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    assert_eq!(partial.bytes().await.unwrap().as_ref(), b"root");
    let head_partial = client
        .head(format!("{base}/api/fs/download?path=note.txt"))
        .header(header::RANGE, "bytes=5-")
        .send()
        .await
        .unwrap();
    assert_eq!(head_partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        head_partial.headers().get(header::CONTENT_LENGTH).unwrap(),
        "5"
    );
    assert!(head_partial.bytes().await.unwrap().is_empty());
    let unsatisfiable = client
        .get(format!("{base}/api/fs/download?path=note.txt"))
        .header(header::RANGE, "bytes=99-")
        .send()
        .await
        .unwrap();
    assert_eq!(unsatisfiable.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        unsatisfiable.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes */10"
    );

    // NT namespace paths are refused before resolution.
    assert_eq!(
        client
            .post(format!("{base}/api/fs/write-text"))
            .json(&json!({"path": "\\\\?\\C:\\secret.txt", "content": "x"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Managed files: expanded credential denylist, link-chain refusal, charset and media proxy.
    std::fs::write(managed.join("placeholder.txt"), "original").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("placeholder.txt", managed.join("config.yaml")).unwrap();
        symlink("config.yaml", managed.join("alias.txt")).unwrap();
    }
    #[cfg(unix)]
    {
        let refused = client
            .post(format!("{base}/api/files/upload"))
            .json(&json!({
                "path": "alias.txt",
                "data_url": data_url("text/plain", b"overwrite")
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            std::fs::read_to_string(managed.join("placeholder.txt")).unwrap(),
            "original"
        );
    }
    for sensitive_path in [".op.env", ".azure/tokens.json", ".config/gcloud/creds"] {
        assert_eq!(
            client
                .post(format!("{base}/api/files/mkdir"))
                .json(&json!({"path": sensitive_path}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN,
            "{sensitive_path}"
        );
    }
    let namespace = client
        .post(format!("{base}/api/files/mkdir"))
        .json(&json!({"path": "\\\\?\\C:\\evil"}))
        .send()
        .await
        .unwrap();
    assert_eq!(namespace.status(), StatusCode::FORBIDDEN);
    std::fs::create_dir_all(managed.join(".azure")).unwrap();
    std::fs::write(managed.join(".azure/token"), "secret").unwrap();
    std::fs::write(managed.join(".op.env"), "TOKEN=1").unwrap();
    std::fs::write(managed.join("visible.txt"), "ok").unwrap();
    let listed: Value = client
        .get(format!("{base}/api/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"visible.txt"), "{names:?}");
    assert!(!names.contains(&".azure"), "{names:?}");
    assert!(!names.contains(&".op.env"), "{names:?}");
    let managed_text = client
        .get(format!("{base}/api/files/download?path=visible.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(managed_text.status(), StatusCode::OK);
    assert_eq!(
        managed_text.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );

    let proxied: Value = client
        .get(format!(
            "{base}/api/media/proxy?url=https://cdn.fal.run/generated"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        proxied["data_url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"),
        "{proxied}"
    );

    // Profile SOUL reads strip a UTF-8 BOM like upstream `utf-8-sig`.
    std::fs::write(worker.join("SOUL.md"), b"\xef\xbb\xbfYou are worker.").unwrap();
    let soul: Value = client
        .get(format!("{base}/api/profiles/worker/soul"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(soul["exists"], json!(true));
    assert_eq!(soul["content"], json!("You are worker."));
}

fn local_stamp(year: i32, month: u32, day: u32, hour: u32) -> (String, String, i64) {
    let naive = chrono::NaiveDate::from_ymd_opt(year, month, day)
        .unwrap()
        .and_hms_opt(hour, 0, 0)
        .unwrap();
    let local = Local.from_local_datetime(&naive).single().unwrap();
    (
        local.to_rfc3339(),
        naive.format("%Y-%m-%d_%H-%M-%S").to_string(),
        local.timestamp(),
    )
}

#[tokio::test]
async fn dashboard_cron_trigger_resume_conflict_and_run_reconciliation() {
    let (_dir, root) = test_root();
    std::fs::write(root.join("config.yaml"), "model:\n  default: m\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "trigger-resume", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = job["id"].as_str().unwrap().to_owned();
    let paused: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/pause"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paused["state"], json!("paused"));
    let triggered: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/trigger"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(triggered["enabled"], json!(true));
    assert_eq!(triggered["state"], json!("scheduled"));
    assert!(triggered.get("manual_run_at").is_some(), "{triggered}");

    let claimed_job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "already-claimed", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let claimed_id = claimed_job["id"].as_str().unwrap().to_owned();
    let claims = SqliteCronClaims::open(root.clone()).await.unwrap();
    claims
        .try_claim_at(&claimed_id, "2026-01-02T00:00:00Z", 1_700_000_000)
        .await
        .unwrap()
        .unwrap();
    let conflict = client
        .post(format!("{base}/api/cron/jobs/{claimed_id}/trigger"))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let detail = conflict.json::<Value>().await.unwrap();
    assert!(
        detail["detail"]
            .as_str()
            .unwrap()
            .contains("already running or was claimed"),
        "{detail}"
    );

    // Live claim still shows as a claimed run row.
    let claimed_runs: Value = client
        .get(format!("{base}/api/cron/jobs/{claimed_id}/runs?limit=5"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let claimed_rows = claimed_runs["runs"].as_array().unwrap();
    assert_eq!(claimed_rows.len(), 1);
    assert_eq!(claimed_rows[0]["status"], json!("claimed"));
    assert_eq!(claimed_rows[0]["job_id"], json!(claimed_id));

    // Run history reconciles a succeeded output doc with its ledger outcome.
    let doc_job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "doc-job", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let doc_id = doc_job["id"].as_str().unwrap().to_owned();
    let (doc_occurrence, doc_stem, doc_epoch) = local_stamp(2026, 1, 1, 12);
    let doc_claim = claims
        .try_claim_at(&doc_id, &doc_occurrence, doc_epoch)
        .await
        .unwrap()
        .unwrap();
    claims
        .finish(&doc_claim, CronOutcome::Succeeded)
        .await
        .unwrap();
    let output_dir = root.join("cron/output").join(&doc_id);
    std::fs::create_dir_all(&output_dir).unwrap();
    std::fs::write(
        output_dir.join(format!("{doc_stem}.md")),
        "script completed\nwith details",
    )
    .unwrap();
    let runs: Value = client
        .get(format!("{base}/api/cron/jobs/{doc_id}/runs?limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = runs["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let doc = &rows[0];
    assert_eq!(doc["source"], json!("cron_output"));
    assert_eq!(doc["preview"], json!("script completed with details"));
    assert_eq!(
        doc["title"],
        json!("SUCCEEDED · script completed with details")
    );
    assert!(
        doc["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("cron_output:{doc_id}:{doc_stem}")),
        "{doc}"
    );

    // Terminal ledger rows: a failed attempt becomes a metadata row, and a cancelled attempt
    // folds into its matching session with the stop reason in the title.
    let ledger_job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "ledger", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ledger_id = ledger_job["id"].as_str().unwrap().to_owned();
    let failed_job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "failed-job", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let failed_job_id = failed_job["id"].as_str().unwrap().to_owned();
    let (failed_occurrence, _, failed_epoch) = local_stamp(2026, 1, 2, 12);
    let failed_claim = claims
        .try_claim_at(&failed_job_id, &failed_occurrence, failed_epoch)
        .await
        .unwrap()
        .unwrap();
    claims
        .finish(&failed_claim, CronOutcome::Failed)
        .await
        .unwrap();
    let failed_runs: Value = client
        .get(format!(
            "{base}/api/cron/jobs/{failed_job_id}/runs?limit=10"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let failed_rows = failed_runs["runs"].as_array().unwrap();
    let failed = failed_rows
        .iter()
        .find(|row| row["title"] == "FAILED · Script-only run")
        .expect("failed attempt metadata row");
    assert_eq!(failed["source"], json!("cron_ledger"));
    assert!(
        failed["id"]
            .as_str()
            .unwrap()
            .starts_with(&format!("cron_output:{failed_job_id}:exec:")),
        "{failed}"
    );

    let (cancel_occurrence, _, cancel_epoch) = local_stamp(2026, 1, 3, 12);
    claims
        .try_claim_at(&ledger_id, &cancel_occurrence, cancel_epoch)
        .await
        .unwrap()
        .unwrap();
    let token = hermes_sqlite::cancel_cron_run(&root, &ledger_id, Some("operator stop"))
        .unwrap()
        .expect("claim released");
    assert!(!token.is_empty());
    let session_id = format!("cron_{ledger_id}_{cancel_epoch}");
    seed_session_with_cwd(
        &root,
        &session_id,
        &root,
        "cron",
        Some(cancel_epoch as f64),
        Some((cancel_epoch + 10) as f64),
        Some("cron agent run"),
    )
    .await;
    let ledger_runs: Value = client
        .get(format!("{base}/api/cron/jobs/{ledger_id}/runs?limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ledger_rows = ledger_runs["runs"].as_array().unwrap();
    assert_eq!(ledger_rows.len(), 1, "{ledger_rows:?}");
    let session = ledger_rows
        .iter()
        .find(|row| row["id"] == session_id)
        .expect("cancelled session row");
    assert_eq!(session["title"], json!("CANCELLED · operator stop"));
    assert_eq!(session["source"], json!("cron"));
}
