//! Deterministic loopback tests for dashboard remaining-routers slice 4: git `gh` auth/ship-info/
//! PR flows (fake `GhRunner`), managed-root `/api/files*` plus file tickets and `/api/media/proxy`
//! (tempdirs + fake media fetcher), and agent-plugin install/enable/disable/delete/update/activate
//! mutations (local fixture plugins + injectable driver). No network or sleeps.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};

use super::git::GhRunner;
use super::managed_files_admin::{MediaFetchResponse, MediaProxyFetcher, ReqwestMediaProxyFetcher};
use super::plugins_admin::AgentPluginDriver;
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

// ---------------------------------------------------------------------------
// Git GitHub flows (fake gh runner)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeGhState {
    available: bool,
    calls: Vec<(PathBuf, Vec<String>)>,
    responses: VecDeque<(bool, String, String)>,
}

struct FakeGh {
    state: Mutex<FakeGhState>,
}

impl FakeGh {
    fn new(available: bool, responses: Vec<(bool, String, String)>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeGhState {
                available,
                calls: Vec::new(),
                responses: responses.into(),
            }),
        })
    }

    fn queue(&self, available: bool, responses: Vec<(bool, String, String)>) {
        let mut state = self.state.lock().unwrap();
        state.available = available;
        state.responses = responses.into();
    }

    fn calls(&self) -> Vec<(PathBuf, Vec<String>)> {
        self.state.lock().unwrap().calls.clone()
    }
}

impl GhRunner for FakeGh {
    fn available(&self) -> bool {
        self.state.lock().unwrap().available
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> (bool, String, String) {
        let mut state = self.state.lock().unwrap();
        state.calls.push((
            cwd.to_path_buf(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        ));
        state
            .responses
            .pop_front()
            .unwrap_or((false, String::new(), String::new()))
    }
}

#[tokio::test]
async fn dashboard_git_gh_routes_use_injectable_runner_and_cache_auth() {
    let (_dir, root) = test_root();
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = repo_dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let gh = FakeGh::new(true, vec![(true, String::new(), String::new())]);
    let dash = dashboard(None);
    dash.set_gh_runner(gh.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    assert_eq!(
        no_redirect_client()
            .get(format!("{base}/api/git/gh-auth"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let first: Value = client
        .get(format!("{base}/api/git/gh-auth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(first, json!({"available": true, "authenticated": true}));
    let cached: Value = client
        .get(format!("{base}/api/git/gh-auth"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cached, first);
    assert_eq!(gh.calls().len(), 1);
    assert_eq!(gh.calls()[0].1, vec!["auth", "status"]);

    gh.queue(
        true,
        vec![(false, String::new(), "not logged in".to_owned())],
    );
    let refreshed: Value = client
        .get(format!("{base}/api/git/gh-auth?refresh=true"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        refreshed,
        json!({"available": true, "authenticated": false})
    );
    assert_eq!(gh.calls().len(), 2);

    // Missing gh: available=false, authenticated=false.
    gh.queue(false, vec![]);
    let unavailable: Value = client
        .get(format!("{base}/api/git/gh-auth?refresh=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        unavailable,
        json!({"available": false, "authenticated": false})
    );

    // ship-info: auth + PR view.
    gh.queue(
        true,
        vec![
            (true, String::new(), String::new()),
            (
                true,
                json!({"url": "https://github.com/o/r/pull/7", "state": "OPEN", "number": 7})
                    .to_string(),
                String::new(),
            ),
        ],
    );
    let ship: Value = client
        .get(format!(
            "{base}/api/git/review/ship-info?path={}",
            repo.display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ship,
        json!({
            "ghReady": true,
            "pr": {"url": "https://github.com/o/r/pull/7", "state": "OPEN", "number": 7}
        })
    );
    gh.queue(true, vec![(false, String::new(), String::new())]);
    let unauthed: Value = client
        .get(format!(
            "{base}/api/git/review/ship-info?path={}",
            repo.display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unauthed, json!({"ghReady": false, "pr": null}));
    let not_dir: Value = client
        .get(format!(
            "{base}/api/git/review/ship-info?path={}",
            repo.join("missing").display()
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(not_dir, json!({"ghReady": false, "pr": null}));

    // pr-list: repo view + graphql aliases, cross-repo branches ignored.
    let graphql = json!({
        "data": {"repository": {
            "b0": {"nodes": [
                {"headRefName": "feature", "isDraft": false, "number": 9, "state": "OPEN",
                 "title": "own", "url": "https://github.com/o/r/pull/9", "isCrossRepository": false},
                {"headRefName": "feature", "isDraft": true, "number": 10, "state": "MERGED",
                 "title": "fork", "url": "https://github.com/f/r/pull/10", "isCrossRepository": true}
            ]},
            "n0": {"headRefName": "recovered", "isDraft": true, "number": 42, "state": "CLOSED",
                   "title": "recovered", "url": "https://github.com/o/r/pull/42", "isCrossRepository": true}
        }}
    });
    gh.queue(
        true,
        vec![
            (true, "owner/name\n".to_owned(), String::new()),
            (true, graphql.to_string(), String::new()),
            (
                true,
                json!({
                    "data": {"repository": {
                        "n0": {"headRefName": "recovered", "isDraft": true, "number": 42,
                               "state": "CLOSED", "title": "recovered",
                               "url": "https://github.com/o/r/pull/42", "isCrossRepository": true}
                    }}
                })
                .to_string(),
                String::new(),
            ),
        ],
    );
    let prs: Value = client
        .post(format!("{base}/api/git/review/pr-list"))
        .json(&json!({
            "path": repo.display().to_string(),
            "branches": ["feature", "feature", ""],
            "numbers": [42, 42]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        prs,
        json!({
            "ghReady": true,
            "prs": [
                {"branch": "feature", "draft": false, "number": 9, "state": "open",
                 "title": "own", "url": "https://github.com/o/r/pull/9"},
                {"branch": "recovered", "draft": true, "number": 42, "state": "closed",
                 "title": "recovered", "url": "https://github.com/o/r/pull/42"}
            ]
        })
    );
    let list_calls = gh.calls();
    let graphql_calls: Vec<&(PathBuf, Vec<String>)> = list_calls
        .iter()
        .filter(|(_, args)| args.first().map(String::as_str) == Some("api"))
        .collect();
    assert_eq!(graphql_calls.len(), 2, "{list_calls:?}");
    assert_eq!(graphql_calls[0].1[1], "graphql");
    let branch_query = &graphql_calls[0].1[3];
    assert!(branch_query.starts_with("query="), "{branch_query}");
    assert!(branch_query.contains("b0: pullRequests"), "{branch_query}");
    assert!(!branch_query.contains("n0: pullRequest"), "{branch_query}");
    let number_query = &graphql_calls[1].1[3];
    assert!(
        number_query.contains("n0: pullRequest(number: 42)"),
        "{number_query}"
    );

    gh.queue(true, vec![(true, "owner/name\n".to_owned(), String::new())]);
    let empty: Value = client
        .post(format!("{base}/api/git/review/pr-list"))
        .json(&json!({"path": repo.display().to_string(), "branches": [], "numbers": []}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty, json!({"ghReady": false, "prs": []}));

    // create-pr: failure tail -> 400; success URL -> 200.
    gh.queue(
        true,
        vec![(
            false,
            String::new(),
            "no commits between main and feature".to_owned(),
        )],
    );
    let failed = client
        .post(format!("{base}/api/git/review/create-pr"))
        .json(&json!({"path": repo.display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_REQUEST);
    let detail = failed.json::<Value>().await.unwrap();
    assert!(
        detail["detail"]
            .as_str()
            .unwrap()
            .contains("gh pr create failed: no commits between main and feature"),
        "{detail}"
    );
    gh.queue(
        true,
        vec![(
            true,
            "https://github.com/o/r/pull/11\n".to_owned(),
            String::new(),
        )],
    );
    let created: Value = client
        .post(format!("{base}/api/git/review/create-pr"))
        .json(&json!({"path": repo.display().to_string()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created, json!({"url": "https://github.com/o/r/pull/11"}));

    gh.queue(false, vec![]);
    let missing_gh = client
        .post(format!("{base}/api/git/review/create-pr"))
        .json(&json!({"path": repo.display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_gh.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Managed files, tickets and media proxy
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeMediaState {
    calls: Vec<String>,
    responses: VecDeque<Result<MediaFetchResponse, String>>,
}

struct FakeMedia {
    state: Mutex<FakeMediaState>,
}

impl FakeMedia {
    fn new(responses: Vec<Result<MediaFetchResponse, String>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(FakeMediaState {
                calls: Vec::new(),
                responses: responses.into(),
            }),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }
}

impl MediaProxyFetcher for FakeMedia {
    fn get(&self, url: &str) -> Result<MediaFetchResponse, String> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(url.to_owned());
        state
            .responses
            .pop_front()
            .unwrap_or_else(|| Err("no response queued".to_owned()))
    }
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", BASE64.encode(bytes))
}

#[tokio::test]
async fn dashboard_managed_files_routes_and_tickets() {
    let (_dir, root) = test_root();
    let managed_dir = tempfile::tempdir().unwrap();
    let managed = managed_dir.path().join("managed");
    std::fs::create_dir_all(&managed).unwrap();
    let dash = dashboard(None);
    dash.set_managed_files_root(Some(managed.clone()));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/files"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // mkdir / upload / read / list.
    let created: Value = client
        .post(format!("{base}/api/files/mkdir"))
        .json(&json!({"path": "newdir"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["ok"], json!(true));
    assert_eq!(created["entry"]["is_directory"], json!(true));
    assert_eq!(created["can_change_path"], json!(false));
    assert_eq!(
        created["root"],
        json!(managed.canonicalize().unwrap().display().to_string())
    );
    let nested: Value = client
        .post(format!("{base}/api/files/mkdir"))
        .json(&json!({"path": "newdir/sub"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(nested["entry"]["name"], json!("sub"));

    let uploaded: Value = client
        .post(format!("{base}/api/files/upload"))
        .json(&json!({"path": "newdir/note.txt", "data_url": data_url("text/plain", b"hello")}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(uploaded["ok"], json!(true));
    assert_eq!(uploaded["entry"]["name"], json!("note.txt"));
    assert_eq!(uploaded["entry"]["size"], json!(5));
    assert_eq!(uploaded["entry"]["is_directory"], json!(false));
    assert_eq!(
        std::fs::read(managed.join("newdir/note.txt")).unwrap(),
        b"hello"
    );

    let read: Value = client
        .get(format!("{base}/api/files/read?path=newdir/note.txt"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read["name"], json!("note.txt"));
    assert_eq!(read["size"], json!(5));
    assert_eq!(read["mime_type"], json!("text/plain"));
    assert_eq!(read["data_url"], json!(data_url("text/plain", b"hello")));

    // overwrite=false conflict, sensitive denial, outside-root denial.
    assert_eq!(
        client
            .post(format!("{base}/api/files/upload"))
            .json(&json!({
                "path": "newdir/note.txt",
                "overwrite": false,
                "data_url": data_url("text/plain", b"x")
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let sensitive = client
        .post(format!("{base}/api/files/upload"))
        .json(&json!({"path": ".env", "data_url": data_url("text/plain", b"SECRET=1")}))
        .send()
        .await
        .unwrap();
    assert_eq!(sensitive.status(), StatusCode::FORBIDDEN);
    let outside = client
        .post(format!("{base}/api/files/mkdir"))
        .json(&json!({"path": "../outside"}))
        .send()
        .await
        .unwrap();
    assert_eq!(outside.status(), StatusCode::BAD_REQUEST);
    let absolute_outside = client
        .get(format!(
            "{base}/api/files/read?path={}",
            managed_dir
                .path()
                .join("managed")
                .join("nope.txt")
                .display()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(absolute_outside.status(), StatusCode::NOT_FOUND);

    // listing: directories first, hidden sensitive filtered.
    std::fs::write(managed.join(".env"), "SECRET=1").unwrap();
    let listing: Value = client
        .get(format!("{base}/api/files"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listing["path"],
        json!(managed.canonicalize().unwrap().display().to_string())
    );
    assert_eq!(listing["parent"], Value::Null);
    let names: Vec<&str> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["newdir"]);

    // mkdir conflict on file.
    std::fs::write(managed.join("plain.txt"), "x").unwrap();
    assert_eq!(
        client
            .post(format!("{base}/api/files/mkdir"))
            .json(&json!({"path": "plain.txt"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );

    // Multipart streaming upload.
    let form = reqwest::multipart::Form::new()
        .part(
            "path".to_owned(),
            reqwest::multipart::Part::text("newdir/stream.bin"),
        )
        .part(
            "overwrite".to_owned(),
            reqwest::multipart::Part::text("true"),
        )
        .part(
            "file".to_owned(),
            reqwest::multipart::Part::bytes(b"streamed".to_vec()).file_name("stream.bin"),
        );
    let streamed: Value = client
        .post(format!("{base}/api/files/upload-stream"))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(streamed["ok"], json!(true));
    assert_eq!(streamed["entry"]["size"], json!(8));
    assert_eq!(
        std::fs::read(managed.join("newdir/stream.bin")).unwrap(),
        b"streamed"
    );

    // delete: locked root refused, non-empty dir needs recursive.
    let root_delete = client
        .request(reqwest::Method::DELETE, format!("{base}/api/files"))
        .json(&json!({"path": "."}))
        .send()
        .await
        .unwrap();
    assert_eq!(root_delete.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        client
            .request(reqwest::Method::DELETE, format!("{base}/api/files"))
            .json(&json!({"path": "newdir"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let deleted: Value = client
        .request(reqwest::Method::DELETE, format!("{base}/api/files"))
        .json(&json!({"path": "newdir", "recursive": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["ok"], json!(true));
    assert!(!managed.join("newdir").exists());
    assert_eq!(
        client
            .request(reqwest::Method::DELETE, format!("{base}/api/files"))
            .json(&json!({"path": "newdir"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Download/stream + Range.
    std::fs::create_dir_all(managed.join("out")).unwrap();
    std::fs::write(managed.join("out/demo.mp4"), b"hello").unwrap();
    std::fs::write(managed.join("out/page.html"), b"<p>no</p>").unwrap();
    let full = client
        .get(format!("{base}/api/files/stream?path=out/demo.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(
        full.headers().get(header::CONTENT_TYPE).unwrap(),
        "video/mp4"
    );
    assert!(
        full.headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("inline;")
    );
    assert_eq!(full.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(
        full.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(full.bytes().await.unwrap().as_ref(), b"hello");
    let partial = client
        .get(format!("{base}/api/files/stream?path=out/demo.mp4"))
        .header(header::RANGE, "bytes=1-3")
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        partial.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 1-3/5"
    );
    assert_eq!(partial.bytes().await.unwrap().as_ref(), b"ell");
    let head = client
        .head(format!("{base}/api/files/stream?path=out/demo.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers().get(header::CONTENT_LENGTH).unwrap(), "5");
    assert!(head.bytes().await.unwrap().is_empty());
    assert_eq!(
        client
            .get(format!("{base}/api/files/stream?path=out/page.html"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        client
            .get(format!("{base}/api/files/stream?path=.env"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let attachment = client
        .get(format!("{base}/api/files/download?path=out/demo.mp4"))
        .send()
        .await
        .unwrap();
    assert_eq!(attachment.status(), StatusCode::OK);
    assert!(
        attachment
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
    let playback = client
        .get(format!("{base}/api/files/download?path=out/demo.mp4"))
        .header("sec-fetch-dest", "video")
        .header(header::RANGE, "bytes=1-3")
        .send()
        .await
        .unwrap();
    assert_eq!(playback.status(), StatusCode::PARTIAL_CONTENT);
    assert!(
        playback
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("inline;")
    );
    assert_eq!(
        playback
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        client
            .get(format!("{base}/api/files/download?path=out/page.html"))
            .header("sec-fetch-dest", "video")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );

    // Tickets: mint, redeem without headers, scope/use limits.
    let minted = client
        .post(format!("{base}/api/files/ticket"))
        .json(&json!({"route": "stream", "path": "out/demo.mp4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(minted.status(), StatusCode::OK);
    assert_eq!(
        minted.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let stream_ticket = minted.json::<Value>().await.unwrap()["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        anonymous
            .post(format!("{base}/api/files/ticket"))
            .json(&json!({"route": "stream", "path": "out/demo.mp4"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for _ in 0..2 {
        let response = anonymous
            .get(format!(
                "{base}/api/files/stream?path=out/demo.mp4&ticket={stream_ticket}"
            ))
            .header(header::RANGE, "bytes=1-3")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"ell");
    }
    assert_eq!(
        anonymous
            .get(format!(
                "{base}/api/files/stream?path=out/page.html&ticket={stream_ticket}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        anonymous
            .get(format!(
                "{base}/api/fs/download?path={}&ticket={stream_ticket}",
                managed.join("out/demo.mp4").display()
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let download_ticket = client
        .post(format!("{base}/api/files/ticket"))
        .json(&json!({
            "route": "download",
            "path": managed.join("out/demo.mp4").display().to_string()
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = managed.join("out/demo.mp4");
    let encoded_path = path.display().to_string().replace(' ', "%20");
    for _ in 0..3 {
        let response = anonymous
            .get(format!(
                "{base}/api/fs/download?path={encoded_path}&ticket={download_ticket}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"hello");
    }
    assert_eq!(
        anonymous
            .get(format!(
                "{base}/api/fs/download?path={encoded_path}&ticket={download_ticket}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let invalid_route = client
        .post(format!("{base}/api/files/ticket"))
        .json(&json!({"route": "other", "path": "out/demo.mp4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_route.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn dashboard_media_proxy_routes_with_fake_fetcher() {
    let (_dir, root) = test_root();
    let png = b"\x89PNG\r\n\x1a\n01234567";
    let media = FakeMedia::new(vec![
        Ok(MediaFetchResponse {
            status: 200,
            content_type: "image/png".to_owned(),
            location: None,
            body: png.to_vec(),
        }),
        Ok(MediaFetchResponse {
            status: 302,
            content_type: String::new(),
            location: Some("https://fal.media/final.png".to_owned()),
            body: Vec::new(),
        }),
        Ok(MediaFetchResponse {
            status: 200,
            content_type: "image/png; charset=binary".to_owned(),
            location: None,
            body: png.to_vec(),
        }),
        Ok(MediaFetchResponse {
            status: 302,
            content_type: String::new(),
            location: Some("https://evil.example/x.png".to_owned()),
            body: Vec::new(),
        }),
        Ok(MediaFetchResponse {
            status: 200,
            content_type: "text/html".to_owned(),
            location: None,
            body: b"<html/>".to_vec(),
        }),
    ]);
    let dash = dashboard(None);
    dash.set_media_fetcher(media.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    assert_eq!(
        no_redirect_client()
            .get(format!(
                "{base}/api/media/proxy?url=https://v3.fal.media/x.png"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    for (url, expected) in [
        ("https://evil.example.com/img.png", StatusCode::FORBIDDEN),
        (
            "https://sub.fal.media.evil.com/img.png",
            StatusCode::FORBIDDEN,
        ),
        ("file:///etc/passwd", StatusCode::BAD_REQUEST),
        ("not a url", StatusCode::BAD_REQUEST),
        ("", StatusCode::BAD_REQUEST),
        ("https://[::1/img.png", StatusCode::BAD_REQUEST),
        ("https://[not-an-ip]:80/img.png", StatusCode::BAD_REQUEST),
        (
            "https://v3.fal.media/x.html",
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        let status = client
            .get(format!("{base}/api/media/proxy"))
            .query(&[("url", url)])
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, expected, "url={url}");
    }
    assert!(media.calls().is_empty());

    let direct: Value = client
        .get(format!("{base}/api/media/proxy"))
        .query(&[("url", "https://v3.fal.media/media/abc123")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        direct,
        json!({"data_url": format!("data:image/png;base64,{}", BASE64.encode(png))})
    );
    assert_eq!(media.calls(), vec!["https://v3.fal.media/media/abc123"]);

    let redirected: Value = client
        .get(format!("{base}/api/media/proxy"))
        .query(&[("url", "https://v3.fal.media/start.png")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        redirected,
        json!({"data_url": format!("data:image/png;base64,{}", BASE64.encode(png))})
    );
    assert_eq!(
        &media.calls()[1..],
        &[
            "https://v3.fal.media/start.png".to_owned(),
            "https://fal.media/final.png".to_owned()
        ]
    );

    assert_eq!(
        client
            .get(format!("{base}/api/media/proxy"))
            .query(&[("url", "https://v3.fal.media/redirect.png")])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/api/media/proxy"))
            .query(&[("url", "https://v3.fal.media/page.png")])
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
}

#[tokio::test]
async fn dashboard_media_proxy_pins_dns_at_connect_time_and_blocks_rebinding() {
    use crate::media::FetchPolicy;
    use hermes_tools::web::safety::DnsLookup;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn spawn_image_server() -> (
        SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<Vec<u8>>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = vec![0u8; 2048];
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            let request = buffer[..read].to_vec();
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 16\r\nConnection: close\r\n\r\n\x89PNG\r\n\x1a\npngbytes",
                )
                .await;
            request
        });
        (address, accepted, handle)
    }

    let (_dir, root) = test_root();
    let png = b"\x89PNG\r\n\x1a\npngbytes";

    // First answer is private: rejected at connect time before any socket opens.
    let (address, accepted, handle) = spawn_image_server().await;
    let lookup: DnsLookup =
        Arc::new(move |_host: &str| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
    let dash = dashboard(None);
    dash.set_media_fetcher(Arc::new(ReqwestMediaProxyFetcher::new(FetchPolicy {
        allow_private: false,
        dns_lookup: Some(lookup),
        ..FetchPolicy::default()
    })));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let failed = client
        .get(format!("{base}/api/media/proxy"))
        .query(&[(
            "url",
            format!("http://rebind.fal.media:{}/img.png", address.port()),
        )])
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    let detail: Value = failed.json().await.unwrap();
    assert!(
        detail["detail"]
            .as_str()
            .unwrap_or("")
            .contains("Image fetch failed"),
        "{detail}"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    handle.abort();

    // Explicit allow_private dials the vetted loopback answer and keeps the host name.
    let (address, accepted, handle) = spawn_image_server().await;
    let lookup: DnsLookup =
        Arc::new(move |_host: &str| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
    let dash = dashboard(None);
    dash.set_media_fetcher(Arc::new(ReqwestMediaProxyFetcher::new(FetchPolicy {
        allow_private: true,
        dns_lookup: Some(lookup),
        ..FetchPolicy::default()
    })));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let proxied: Value = client
        .get(format!("{base}/api/media/proxy"))
        .query(&[(
            "url",
            format!("http://pinned.fal.media:{}/img.png", address.port()),
        )])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        proxied,
        json!({"data_url": format!("data:image/png;base64,{}", BASE64.encode(png))})
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    let request = handle.await.unwrap();
    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
    assert!(
        request.contains(&format!("host: pinned.fal.media:{}", address.port())),
        "{request}"
    );
}

// ---------------------------------------------------------------------------
// Agent plugin mutations
// ---------------------------------------------------------------------------

fn write_plugin(root: &Path, dir: &str, name: &str, body: &str) {
    let plugin = root.join("plugins").join(dir);
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.yaml"),
        format!("name: {name}\nversion: 1.0.0\ndescription: demo plugin\n"),
    )
    .unwrap();
    std::fs::write(plugin.join("__init__.py"), "").unwrap();
    if !body.is_empty() {
        std::fs::write(plugin.join("marker.txt"), body).unwrap();
    }
}

struct FakePluginDriver {
    updates: Mutex<Vec<(String, bool, bool)>>,
    update_all_calls: Mutex<usize>,
    activation: Mutex<Option<(Option<Value>, bool)>>,
}

impl AgentPluginDriver for FakePluginDriver {
    fn install(
        &self,
        _root: &Path,
        identifier: &str,
        _catalog_name: Option<&str>,
        _reference: Option<&str>,
        _force: bool,
        _enable: bool,
    ) -> Value {
        json!({"ok": true, "plugin_name": identifier, "after_install_path": "/secret/path"})
    }

    fn update(&self, _root: &Path, name: &str, accept: bool, force: bool) -> Value {
        self.updates
            .lock()
            .unwrap()
            .push((name.to_owned(), accept, force));
        if !force {
            json!({
                "ok": false,
                "consent_required": true,
                "error": "adds tools",
                "delta": {"tools": ["new_tool"]}
            })
        } else {
            json!({"ok": true, "name": name, "unchanged": false})
        }
    }

    fn update_all(&self, _root: &Path) -> Value {
        *self.update_all_calls.lock().unwrap() += 1;
        json!({
            "results": [{"name": "demo", "status": "updated", "detail": ""}],
            "skipped": [],
            "current": 1
        })
    }

    fn activate(&self, _root: &Path, _name: &str) -> (Option<Value>, bool) {
        self.activation
            .lock()
            .unwrap()
            .clone()
            .unwrap_or((None, false))
    }
}

#[tokio::test]
async fn dashboard_agent_plugin_mutations_and_activation() {
    let (_dir, root) = test_root();
    write_plugin(&root, "demo", "demo-plugin", "one");
    std::fs::write(
        root.join("config.yaml"),
        "# keep comment\nplugins:\n  disabled:\n    - demo\n",
    )
    .unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("fresh");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("plugin.yaml"),
        "name: fresh-plugin\nversion: 1.0.0\ndescription: fresh plugin\n",
    )
    .unwrap();
    std::fs::write(source.join("__init__.py"), "").unwrap();
    std::fs::write(source.join("marker.txt"), "fresh").unwrap();

    let driver = Arc::new(FakePluginDriver {
        updates: Mutex::new(Vec::new()),
        update_all_calls: Mutex::new(0),
        activation: Mutex::new(Some((Some(json!({"name": "demo-plugin"})), false))),
    });
    let dash = dashboard(None);
    dash.set_agent_plugin_driver(driver.clone());
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .post(format!("{base}/api/dashboard/agent-plugins/install"))
            .json(&json!({"identifier": "x"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Enable/disable config selection with comment preservation and canonical key.
    let enabled: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/demo/enable"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(enabled["ok"], json!(true), "enable response: {enabled}");
    assert_eq!(enabled["name"], json!("demo-plugin"));
    assert_eq!(enabled["unchanged"], json!(false));
    assert_eq!(enabled["activation"], json!({"name": "demo-plugin"}));
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(raw.contains("# keep comment"), "{raw}");
    let config = hermes_config::document::parse_document(&raw).unwrap();
    assert_eq!(config["plugins"]["enabled"], json!(["demo-plugin"]));
    assert_eq!(config["plugins"]["disabled"], json!([]));
    let again: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/demo/enable"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        again,
        json!({"ok": true, "name": "demo-plugin", "unchanged": true, "restart_required": false})
    );
    let disabled: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/demo/disable"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        disabled,
        json!({"ok": true, "name": "demo-plugin", "unchanged": false, "restart_required": true})
    );
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["enabled"], json!([]));
    assert_eq!(config["plugins"]["disabled"], json!(["demo-plugin"]));
    let unknown = client
        .post(format!("{base}/api/dashboard/agent-plugins/ghost/enable"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    assert!(
        unknown.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("is not installed or bundled")
    );

    // Install: validation, injected driver result strips internal path.
    assert_eq!(
        client
            .post(format!("{base}/api/dashboard/agent-plugins/install"))
            .json(&json!({"identifier": ""}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let installed: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/install"))
        .json(&json!({"identifier": "owner/repo"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        installed["ok"],
        json!(true),
        "install response: {installed}"
    );
    assert_eq!(installed["plugin_name"], json!("owner/repo"));
    assert!(installed.get("after_install_path").is_none());

    // Update: client-decides 200, force forwarded, update-all delegates.
    let blocked: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/demo/update"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(blocked["ok"], json!(false));
    assert_eq!(blocked["consent_required"], json!(true));
    let updated: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/demo/update"))
        .json(&json!({"force": true, "accept_capabilities": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["ok"], json!(true));
    assert_eq!(
        driver.updates.lock().unwrap().as_slice(),
        &[
            ("demo".to_owned(), false, false),
            ("demo".to_owned(), true, true)
        ]
    );
    let all: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/update-all"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all["current"], json!(1));
    assert_eq!(*driver.update_all_calls.lock().unwrap(), 1);

    // Activate validates home and delegates for known profiles.
    let activation: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/activate"))
        .json(&json!({"name": "demo", "home": root.display().to_string()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        activation,
        json!({"ok": true, "activation": {"name": "demo-plugin"}})
    );
    let bad_home = client
        .post(format!("{base}/api/dashboard/agent-plugins/activate"))
        .json(&json!({"name": "demo", "home": source_dir.path().display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_home.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        client
            .post(format!("{base}/api/dashboard/agent-plugins/activate"))
            .json(&json!({"name": "", "home": root.display().to_string()}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    *driver.activation.lock().unwrap() = Some((None, true));
    let failed: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/activate"))
        .json(&json!({"name": "demo", "home": root.display().to_string()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        failed,
        json!({"ok": false, "error": "Plugin did not load in the backend"})
    );

    // Delete removes the user tree and cleans config aliases.
    write_plugin(&root, "toremove", "remove-me", "x");
    let deleted: Value = client
        .request(
            reqwest::Method::DELETE,
            format!("{base}/api/dashboard/agent-plugins/toremove"),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["ok"], json!(true));
    assert_eq!(deleted["name"], json!("toremove"));
    assert!(!root.join("plugins/toremove").exists());
    assert_eq!(
        client
            .request(
                reqwest::Method::DELETE,
                format!("{base}/api/dashboard/agent-plugins/toremove"),
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    write_plugin(&root, "fresh", "fresh-plugin", "fresh");
    let _ = source;
}

#[tokio::test]
async fn dashboard_agent_plugin_default_driver_installs_local_directory() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let source_dir = tempfile::tempdir().unwrap();
    let source = source_dir.path().join("localdemo");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        source.join("plugin.yaml"),
        "name: local-demo\nversion: 1.0.0\ndescription: local demo\n",
    )
    .unwrap();
    std::fs::write(source.join("__init__.py"), "").unwrap();
    std::fs::write(source.join("marker.txt"), "local").unwrap();

    let remote = client
        .post(format!("{base}/api/dashboard/agent-plugins/install"))
        .json(&json!({"identifier": "owner/repo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(remote.status(), StatusCode::BAD_REQUEST);
    assert!(
        remote.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("Remote plugin installation")
    );

    let installed: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/install"))
        .json(&json!({"identifier": source.display().to_string(), "enable": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        installed["ok"],
        json!(true),
        "install response: {installed}"
    );
    assert_eq!(installed["plugin_name"], json!("local-demo"));
    assert_eq!(installed["enabled"], json!(true));
    assert_eq!(installed["activation"]["name"], json!("local-demo"));
    assert_eq!(
        std::fs::read(root.join("plugins/localdemo/marker.txt")).unwrap(),
        b"local"
    );
    let config = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["plugins"]["enabled"], json!(["local-demo"]));
    let duplicate = client
        .post(format!("{base}/api/dashboard/agent-plugins/install"))
        .json(&json!({"identifier": source.display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), StatusCode::BAD_REQUEST);
    assert!(
        duplicate.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("already installed")
    );
    let forced: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/install"))
        .json(&json!({
            "identifier": source.display().to_string(),
            "force": true,
            "enable": false
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(forced["ok"], json!(true));
    assert_eq!(forced["enabled"], json!(false));
    let unit: Value = client
        .post(format!("{base}/api/dashboard/agent-plugins/update-all"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unit, json!({"results": [], "skipped": [], "current": 0}));
}
