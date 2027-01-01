use std::io::{BufRead, Read, Write};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};

use super::*;

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A user who pastes `<code>#<state>` copied from the printed authorize link.
struct Pasting(Shared, String);

impl Read for Pasting {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        Ok(0)
    }
}

impl BufRead for Pasting {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        Ok(&[])
    }
    fn consume(&mut self, _: usize) {}
    fn read_line(&mut self, buf: &mut String) -> std::io::Result<usize> {
        let printed = String::from_utf8(self.0.0.lock().unwrap().clone()).unwrap();
        let url = printed
            .lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("https://claude.ai/oauth/authorize?")
            })
            .unwrap();
        let state = reqwest::Url::parse(&format!("https://x/?{url}"))
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        let state = if self.1.is_empty() {
            state
        } else {
            self.1.clone()
        };
        buf.push_str(&format!("authcode123#{state}\n"));
        Ok(buf.len())
    }
}

type Seen = Arc<Mutex<Vec<Value>>>;

async fn serve(status_ok: bool) -> (String, Seen) {
    let seen: Seen = Arc::default();
    async fn token(
        State((ok, seen)): State<(bool, Seen)>,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        seen.lock().unwrap().push(body);
        if ok {
            Json(json!({"access_token": "sk-ant-oat01-new", "refresh_token": "r-new", "expires_in": 7200, "scope": "user:inference user:profile"})).into_response()
        } else {
            (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "gone"})),
            )
                .into_response()
        }
    }
    let app = axum::Router::new()
        .route("/v1/oauth/token", post(token))
        .with_state((status_ok, seen.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/v1/oauth/token"), seen)
}

#[test]
fn pkce_challenge_is_the_s256_of_the_verifier() {
    let (verifier, challenge) = generate_pkce();
    assert_eq!(challenge, base64url(&Sha256::digest(verifier.as_bytes())));
    assert_eq!(verifier.len(), 43);
    // RFC 7636 appendix B vector.
    assert_eq!(
        base64url(&Sha256::digest(
            b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        )),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[tokio::test]
async fn login_exchanges_the_pasted_code_at_the_token_endpoint() {
    let (url, seen) = serve(true).await;
    let shared = Shared(Arc::default());
    let mut out = shared.clone();
    let mut input = Pasting(shared.clone(), String::new());
    let state = login(&mut input, &mut out, &[url], false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.access_token, "sk-ant-oat01-new");
    assert_eq!(state.refresh_token, "r-new");
    assert_eq!(state.scopes, ["user:inference", "user:profile"]);
    assert!(state.expires_at_ms > now_ms() + 7_000_000);
    let body = seen.lock().unwrap()[0].clone();
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["client_id"], CLIENT_ID);
    assert_eq!(body["code"], "authcode123");
    assert_eq!(body["redirect_uri"], REDIRECT_URI);
    // The verifier hashes to the challenge in the printed link.
    let printed = String::from_utf8(shared.0.lock().unwrap().clone()).unwrap();
    let link = printed
        .lines()
        .find(|l| l.trim().starts_with("https://claude.ai"))
        .unwrap();
    let challenge = reqwest::Url::parse(link.trim())
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == "code_challenge")
        .unwrap()
        .1
        .into_owned();
    let verifier = body["code_verifier"].as_str().unwrap();
    assert_eq!(base64url(&Sha256::digest(verifier.as_bytes())), challenge);
    let credential = pool_credential(&state, "me".into());
    assert_eq!(credential.source, PKCE_SOURCE);
    assert!(is_pkce_credential(&credential));
}

#[tokio::test]
async fn a_state_mismatch_aborts_without_calling_the_endpoint() {
    let (url, seen) = serve(true).await;
    let shared = Shared(Arc::default());
    let mut out = shared.clone();
    let mut input = Pasting(shared, "forged".into());
    assert!(
        login(&mut input, &mut out, &[url], false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_rejected_exchange_reports_and_a_dead_refresh_is_terminal() {
    let (url, _) = serve(false).await;
    let shared = Shared(Arc::default());
    let mut out = shared.clone();
    let mut input = Pasting(shared.clone(), String::new());
    assert!(
        login(&mut input, &mut out, std::slice::from_ref(&url), false)
            .await
            .unwrap()
            .is_none()
    );
    let printed = String::from_utf8(shared.0.lock().unwrap().clone()).unwrap();
    assert!(printed.contains("Token exchange failed"), "{printed}");
    let credential = pool_credential(&token_state(&json!({"access_token": "a"}), "r"), "x".into());
    let error = refresh_with(&credential, &[url]).await.unwrap_err();
    assert!(error.terminal);
    assert_eq!(error.code.as_deref(), Some("invalid_grant"));
}

#[tokio::test]
async fn refresh_rotates_the_pair() {
    let (url, seen) = serve(true).await;
    let credential = pool_credential(
        &token_state(&json!({"access_token": "a", "refresh_token": "r-old"}), ""),
        "x".into(),
    );
    let updated = refresh_with(&credential, &[url]).await.unwrap();
    assert_eq!(updated.access_token, "sk-ant-oat01-new");
    assert_eq!(updated.refresh_token.as_deref(), Some("r-new"));
    assert_eq!(seen.lock().unwrap()[0]["refresh_token"], "r-old");
}

#[test]
fn writing_rotated_claude_code_credentials_preserves_metadata_and_scopes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".credentials.json");
    std::fs::write(
        &path,
        json!({
            "claudeAiOauth": {
                "accessToken": "old",
                "refreshToken": "old-refresh",
                "expiresAt": 1,
                "subscriptionType": "max",
                "rateLimitTier": "tier-1",
                "scopes": ["user:inference"],
                "refreshTokenExpiresAt": 5
            },
            "other": {"keep": true}
        })
        .to_string(),
    )
    .unwrap();
    let state = TokenState {
        access_token: "new-access".to_owned(),
        refresh_token: "new-refresh".to_owned(),
        expires_at_ms: 9_999_999,
        scopes: vec!["user:inference".to_owned(), "user:profile".to_owned()],
    };
    write_claude_code_credentials_at(&path, &state).unwrap();
    let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(written["other"]["keep"], true);
    assert_eq!(written["claudeAiOauth"]["accessToken"], "new-access");
    assert_eq!(written["claudeAiOauth"]["refreshToken"], "new-refresh");
    assert_eq!(written["claudeAiOauth"]["expiresAt"], 9_999_999);
    assert_eq!(written["claudeAiOauth"]["subscriptionType"], "max");
    assert_eq!(written["claudeAiOauth"]["rateLimitTier"], "tier-1");
    assert_eq!(
        written["claudeAiOauth"]["scopes"],
        json!(["user:inference", "user:profile"])
    );
    assert!(
        written["claudeAiOauth"]
            .get("refreshTokenExpiresAt")
            .is_none()
    );
    // Corrupt existing files fail instead of being clobbered.
    std::fs::write(&path, "not json").unwrap();
    assert!(write_claude_code_credentials_at(&path, &state).is_err());
}

#[test]
fn claude_code_credentials_file_is_read_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".credentials.json");
    let future = now_ms() + 3_600_000;
    std::fs::write(
        &path,
        json!({"claudeAiOauth": {"accessToken": "tok", "refreshToken": "ref", "expiresAt": future}}).to_string(),
    )
    .unwrap();
    let creds = read_credentials_file(&path).unwrap();
    assert_eq!(creds.access_token, "tok");
    assert_eq!(creds.refresh_token.as_deref(), Some("ref"));
    assert!(creds.is_valid());
    std::fs::write(
        &path,
        json!({"claudeAiOauth": {"accessToken": "tok", "expiresAt": 5}}).to_string(),
    )
    .unwrap();
    assert!(!read_credentials_file(&path).unwrap().is_valid());
    std::fs::write(&path, "{}").unwrap();
    assert!(read_credentials_file(&path).is_none());
}

#[derive(Default)]
struct FakeKeychain {
    item: Mutex<Option<(String, Value)>>,
    writes: Mutex<Vec<(String, Value)>>,
    error: Mutex<Option<String>>,
}

impl ClaudeCodeKeychain for FakeKeychain {
    fn find_item(&self, spent_refresh_token: &str) -> Result<Option<(String, Value)>, String> {
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(error);
        }
        let item = self.item.lock().unwrap().clone();
        Ok(item.filter(|(_, payload)| {
            payload
                .get("claudeAiOauth")
                .and_then(|oauth| oauth.get("refreshToken"))
                .and_then(Value::as_str)
                == Some(spent_refresh_token)
        }))
    }

    fn write_item(&self, account: &str, payload: &Value) -> Result<(), String> {
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Err(error);
        }
        self.writes
            .lock()
            .unwrap()
            .push((account.to_owned(), payload.clone()));
        Ok(())
    }
}

#[test]
fn keychain_mirror_preserves_metadata_updates_scopes_and_skips_other_logins() {
    let state = TokenState {
        access_token: "new-access".to_owned(),
        refresh_token: "new-refresh".to_owned(),
        expires_at_ms: 9_999_999,
        scopes: vec!["user:inference".to_owned(), "user:profile".to_owned()],
    };
    let keychain = FakeKeychain::default();
    *keychain.item.lock().unwrap() = Some((
        "claude-account".to_owned(),
        json!({
            "claudeAiOauth": {
                "accessToken": "old-access",
                "refreshToken": "old-refresh",
                "expiresAt": 1,
                "subscriptionType": "max",
                "rateLimitTier": "tier-1",
                "scopes": ["user:inference"],
                "refreshTokenExpiresAt": 5,
                "accountUuid": "acct-1"
            },
            "other": {"keep": true}
        }),
    ));
    mirror_claude_code_credentials_to_keychain(&keychain, &state, "old-refresh").unwrap();
    {
        let writes = keychain.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "claude-account");
        let payload = &writes[0].1;
        assert_eq!(payload["other"]["keep"], true);
        assert_eq!(payload["claudeAiOauth"]["accessToken"], "new-access");
        assert_eq!(payload["claudeAiOauth"]["refreshToken"], "new-refresh");
        assert_eq!(payload["claudeAiOauth"]["expiresAt"], 9_999_999);
        assert_eq!(payload["claudeAiOauth"]["subscriptionType"], "max");
        assert_eq!(payload["claudeAiOauth"]["rateLimitTier"], "tier-1");
        assert_eq!(payload["claudeAiOauth"]["accountUuid"], "acct-1");
        assert_eq!(
            payload["claudeAiOauth"]["scopes"],
            json!(["user:inference", "user:profile"])
        );
        assert!(
            payload["claudeAiOauth"]
                .get("refreshTokenExpiresAt")
                .is_none()
        );
    }

    // No item holding the spent pair (missing or another login) is a no-op, never a new item.
    let empty = FakeKeychain::default();
    mirror_claude_code_credentials_to_keychain(&empty, &state, "old-refresh").unwrap();
    assert!(empty.writes.lock().unwrap().is_empty());
    let different = FakeKeychain::default();
    *different.item.lock().unwrap() = Some((
        "claude-account".to_owned(),
        json!({"claudeAiOauth": {"refreshToken": "someone-else"}}),
    ));
    mirror_claude_code_credentials_to_keychain(&different, &state, "old-refresh").unwrap();
    assert!(different.writes.lock().unwrap().is_empty());
    // Empty spent token never touches the keychain.
    mirror_claude_code_credentials_to_keychain(&keychain, &state, "").unwrap();
    assert_eq!(keychain.writes.lock().unwrap().len(), 1);
}

#[test]
fn keychain_line_limit_and_unreadable_item_fail_closed() {
    let state = TokenState {
        access_token: "new-access".to_owned(),
        refresh_token: "new-refresh".to_owned(),
        expires_at_ms: 9_999_999,
        scopes: Vec::new(),
    };
    let huge = "x".repeat(4000);
    let keychain = FakeKeychain::default();
    *keychain.item.lock().unwrap() = Some((
        "claude-account".to_owned(),
        json!({"claudeAiOauth": {"refreshToken": "old-refresh", "padding": huge}}),
    ));
    assert!(claude_code_keychain_blocks_refresh(
        &keychain,
        "old-refresh"
    ));
    let error =
        mirror_claude_code_credentials_to_keychain(&keychain, &state, "old-refresh").unwrap_err();
    assert!(error.message.contains("too large"), "{}", error.message);
    assert!(keychain.writes.lock().unwrap().is_empty());

    let small = FakeKeychain::default();
    *small.item.lock().unwrap() = Some((
        "claude-account".to_owned(),
        json!({"claudeAiOauth": {"refreshToken": "old-refresh"}}),
    ));
    assert!(!claude_code_keychain_blocks_refresh(&small, "old-refresh"));
    assert!(!claude_code_keychain_blocks_refresh(
        &small,
        "another-refresh"
    ));

    let failing = FakeKeychain::default();
    *failing.error.lock().unwrap() = Some("security unavailable".to_owned());
    let error =
        mirror_claude_code_credentials_to_keychain(&failing, &state, "old-refresh").unwrap_err();
    assert!(
        error.message.contains("Keychain lookup failed"),
        "{}",
        error.message
    );
}

#[test]
fn write_claude_code_credentials_with_keychain_writes_file_then_mirrors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".credentials.json");
    std::fs::write(
        &path,
        json!({"claudeAiOauth": {"accessToken": "old", "refreshToken": "old-refresh", "expiresAt": 1, "subscriptionType": "pro", "scopes": ["user:inference"]}})
            .to_string(),
    )
    .unwrap();
    let keychain = FakeKeychain::default();
    *keychain.item.lock().unwrap() = Some((
        "claude-account".to_owned(),
        json!({"claudeAiOauth": {"accessToken": "old", "refreshToken": "old-refresh", "expiresAt": 1, "subscriptionType": "pro", "rateLimitTier": "tier-2"}}),
    ));
    let state = TokenState {
        access_token: "new-access".to_owned(),
        refresh_token: "new-refresh".to_owned(),
        expires_at_ms: 9_999_999,
        scopes: Vec::new(),
    };
    write_claude_code_credentials_with_keychain(&path, &state, "old-refresh", &keychain).unwrap();
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(file["claudeAiOauth"]["accessToken"], "new-access");
    assert_eq!(file["claudeAiOauth"]["subscriptionType"], "pro");
    assert_eq!(file["claudeAiOauth"]["scopes"], json!(["user:inference"]));
    let writes = keychain.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].1["claudeAiOauth"]["rateLimitTier"], "tier-2");
    assert_eq!(writes[0].1["claudeAiOauth"]["refreshToken"], "new-refresh");
    let (line, bytes) = keychain_mirror_line("claude-account", &writes[0].1).unwrap();
    assert!(line.starts_with(
        "add-generic-password -U -a \"claude-account\" -s \"Claude Code-credentials\" -X "
    ));
    assert_eq!(bytes, line.trim_end_matches('\n').len());
}
