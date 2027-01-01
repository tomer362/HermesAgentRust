//! Real-profile saved-password resolution through the browser's own autofill
//! (upstream `browser/real_profile_logins.py` resolve half).
//!
//! Chrome's DevTools protocol has no command to read a saved password, and nothing here
//! decrypts the profile's `Login Data` store. Instead the real-profile browser opens the
//! credential's exact saved sign-in URL, receives a trusted pointer click on the sign-in
//! form (which lets Chrome's own PasswordAutofillAgent decrypt and fill the saved password),
//! and the filled value is read back over CDP. The final page origin must equal the handle's
//! saved origin and the autofilled username must equal the handle's username byte-for-byte
//! (an empty saved username is a real identity, never a wildcard), so a redirect or a
//! multi-account chooser can never hand back another site's/account's password.
//!
//! The CDP client is injectable at the endpoint/transport layer (tests use a loopback fake
//! CDP server) and the polling deadlines are explicit in [`LoginAutofillConfig`].

use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::browser::cdp::CdpClient;
use crate::browser::vault::normalize_origin;

/// Polling/deadline configuration. Defaults mirror upstream's 6s form wait, 6s autofill wait,
/// 150ms poll cadence and 20s per-CDP-call timeout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginAutofillConfig {
    pub form_wait: Duration,
    pub autofill_wait: Duration,
    pub poll_interval: Duration,
    pub request_timeout: Duration,
}

impl Default for LoginAutofillConfig {
    fn default() -> Self {
        Self {
            form_wait: Duration::from_secs(6),
            autofill_wait: Duration::from_secs(6),
            poll_interval: Duration::from_millis(150),
            request_timeout: Duration::from_secs(20),
        }
    }
}

impl LoginAutofillConfig {
    /// Immediate-deadline configuration for timeout tests (still allows the first read).
    pub fn immediate() -> Self {
        Self {
            form_wait: Duration::ZERO,
            autofill_wait: Duration::ZERO,
            poll_interval: Duration::from_millis(1),
            request_timeout: Duration::from_secs(2),
        }
    }
}

/// Parsed `{password, username, origin}` autofill readback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutofillRead {
    pub password: String,
    pub username: String,
    pub origin: String,
}

const FORM_JS_HELPER: &str = r#"
const texty = el => {
  if (!el || el.tagName !== 'INPUT') return false;
  const t = (el.type || 'text').toLowerCase();
  return !['password','hidden','submit','button','checkbox','radio','image','file','range','color'].includes(t);
};
const visible = el => {
  if (!el) return false;
  const r = el.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return false;
  const win = el.ownerDocument && el.ownerDocument.defaultView;
  const s = win ? win.getComputedStyle(el) : null;
  return !s || (s.visibility !== 'hidden' && s.display !== 'none');
};
const usernameHint = el => {
  const ac = (el.getAttribute('autocomplete') || '').toLowerCase().split(/\s+/);
  if (ac.includes('username')) return true;
  if ((el.type || '').toLowerCase() === 'email') return true;
  return /user|email|login/.test(((el.name || '') + ' ' + (el.id || '')).toLowerCase());
};
const pwFields = Array.from(document.querySelectorAll('input[type=password]'))
  .filter(visible);
const pw = pwFields.find(p => p.value) || pwFields[0] || null;
const usernameFor = p => {
  if (!p) return null;
  const form = p.form;
  const scope = form ? Array.from(form.elements) : Array.from(document.querySelectorAll('input'));
  const idx = scope.indexOf(p);
  const cutoff = idx < 0 ? scope.length : idx;
  const eligible = scope.filter(e => texty(e) && visible(e));
  const before = eligible.filter(e => scope.indexOf(e) < cutoff);
  const hintedBefore = before.filter(usernameHint);
  if (hintedBefore.length) return hintedBefore[hintedBefore.length - 1];
  if (before.length) return before[before.length - 1];
  const hintedAny = eligible.filter(usernameHint);
  if (hintedAny.length) return hintedAny[0];
  const filled = eligible.filter(e => e.value);
  if (filled.length) return filled[0];
  return eligible.length ? eligible[0] : null;
};
"#;

/// JS returning viewport-centre coordinates of the field to click (username tied to the
/// sign-in form when present, else the password field), or `""` while no form has rendered.
pub fn field_point_js() -> String {
    format!(
        "(() => {{{FORM_JS_HELPER} if (!pw) return ''; const target = usernameFor(pw) || pw; const r = target.getBoundingClientRect(); return JSON.stringify({{x: r.x + r.width / 2, y: r.y + r.height / 2}}); }})()"
    )
}

/// JS reading the autofilled password, its tied username and the page's own origin in one
/// evaluate (so a redirect cannot slip between reads).
pub fn read_password_value_js() -> String {
    format!(
        "(() => {{{FORM_JS_HELPER} const u = usernameFor(pw); return JSON.stringify({{password: pw ? String(pw.value || '') : '', username: u ? String(u.value || '') : '', origin: String(location.origin || '')}}); }})()"
    )
}

fn normalized_origin(value: &str) -> Option<String> {
    normalize_origin(value)
}

/// True when the live page origin equals the handle's saved origin after the vault's own
/// normalization (`:443`/case differences never cause a mismatch).
pub fn same_origin(page_origin: &str, saved_origin: &str) -> bool {
    match (
        normalized_origin(page_origin.trim()),
        normalized_origin(saved_origin.trim()),
    ) {
        (Some(page), Some(saved)) => page == saved,
        _ => false,
    }
}

/// Parse the JSON string (or object) returned by [`field_point_js`].
pub fn parse_field_point(value: &Value) -> Option<(f64, f64)> {
    let parsed = match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    let object = parsed.as_object()?;
    let x = object.get("x")?.as_f64()?;
    let y = object.get("y")?.as_f64()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

/// Parse the JSON string (or object) returned by [`read_password_value_js`].
pub fn parse_autofill_read(value: &Value) -> Option<AutofillRead> {
    let parsed = match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    let object = parsed.as_object()?;
    Some(AutofillRead {
        password: object
            .get("password")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        username: object
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        origin: object
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

/// Apply the origin/account refusals to a parsed autofill read. Returns the password only when
/// it is non-empty, the page origin matches, and the autofilled username matches exactly
/// (including the blank-username identity).
pub fn verify_autofill_read(
    read: &AutofillRead,
    saved_origin: &str,
    saved_username: &str,
) -> Option<String> {
    if read.password.is_empty() {
        return None;
    }
    if !same_origin(&read.origin, saved_origin) {
        return None;
    }
    if read.username != saved_username {
        return None;
    }
    Some(read.password.clone())
}

async fn evaluate_value(
    client: &CdpClient,
    session_id: &str,
    expression: &str,
    config: &LoginAutofillConfig,
) -> Option<Value> {
    let result = client
        .request(
            "Runtime.evaluate",
            json!({"expression": expression, "returnByValue": true}),
            Some(session_id),
            config.request_timeout,
            None,
        )
        .await
        .ok()?;
    if result.pointer("/exceptionDetails").is_some() {
        return None;
    }
    Some(
        result
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null),
    )
}

async fn wait_for_field_point(
    client: &CdpClient,
    session_id: &str,
    config: &LoginAutofillConfig,
    cancel: Option<&CancellationToken>,
) -> Option<(f64, f64)> {
    let expression = field_point_js();
    let deadline = tokio::time::Instant::now() + config.form_wait;
    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let value = evaluate_value(client, session_id, &expression, config).await?;
        if let Some(point) = parse_field_point(&value) {
            return Some(point);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(config.poll_interval.min(remaining)).await;
    }
}

async fn wait_for_autofill(
    client: &CdpClient,
    session_id: &str,
    config: &LoginAutofillConfig,
    cancel: Option<&CancellationToken>,
) -> Option<AutofillRead> {
    let expression = read_password_value_js();
    let deadline = tokio::time::Instant::now() + config.autofill_wait;
    let mut last: Option<AutofillRead> = None;
    loop {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return last;
        }
        let value = evaluate_value(client, session_id, &expression, config).await?;
        let read = parse_autofill_read(&value)?;
        if !read.password.is_empty() {
            return Some(read);
        }
        last = Some(read);
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return last;
        }
        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(config.poll_interval.min(remaining)).await;
    }
}

async fn close_target(client: &CdpClient, target_id: &str, timeout: Duration) {
    let _ = client
        .request(
            "Target.closeTarget",
            json!({"targetId": target_id}),
            None,
            timeout.max(Duration::from_secs(2)),
            None,
        )
        .await;
}

/// Resolve a saved password against a real-profile browser CDP endpoint using upstream's
/// default deadlines. Returns `None` when nothing autofills, the page redirects off the saved
/// origin, the filled account does not match, or the browser/endpoint fails.
pub async fn resolve_login_password(
    cdp_url: &str,
    nav_url: &str,
    origin: &str,
    username: &str,
) -> Option<String> {
    resolve_login_password_with(
        cdp_url,
        nav_url,
        origin,
        username,
        &LoginAutofillConfig::default(),
        None,
    )
    .await
}

/// [`resolve_login_password`] with injectable deadlines/cancellation. Always closes the
/// autofill tab it opened, success or failure.
pub async fn resolve_login_password_with(
    cdp_url: &str,
    nav_url: &str,
    origin: &str,
    username: &str,
    config: &LoginAutofillConfig,
    cancel: Option<&CancellationToken>,
) -> Option<String> {
    let client = CdpClient::connect(cdp_url, config.request_timeout)
        .await
        .ok()?;
    let created = client
        .request(
            "Target.createTarget",
            json!({"url": nav_url}),
            None,
            config.request_timeout,
            cancel,
        )
        .await
        .ok()?;
    let target_id = created
        .get("targetId")
        .and_then(Value::as_str)
        .map(str::to_owned)?;
    let outcome = async {
        let attached = client
            .request(
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
                None,
                config.request_timeout,
                cancel,
            )
            .await
            .ok()?;
        let session_id = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)?;
        let _ = client
            .request(
                "Page.enable",
                json!({}),
                Some(&session_id),
                config.request_timeout,
                cancel,
            )
            .await;
        let _ = client
            .request(
                "Runtime.enable",
                json!({}),
                Some(&session_id),
                config.request_timeout,
                cancel,
            )
            .await;
        let (x, y) = wait_for_field_point(&client, &session_id, config, cancel).await?;
        for event in ["mousePressed", "mouseReleased"] {
            let _ = client
                .request(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": event,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": 1,
                    }),
                    Some(&session_id),
                    config.request_timeout,
                    cancel,
                )
                .await;
        }
        let read = wait_for_autofill(&client, &session_id, config, cancel).await?;
        verify_autofill_read(&read, origin, username)
    }
    .await;
    close_target(&client, &target_id, config.request_timeout).await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use crate::browser::cdp;

    type Handler = Arc<dyn Fn(&Value) -> (Value, Vec<Value>) + Send + Sync>;

    async fn spawn_cdp(handler: Handler) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut byte = [0u8; 1];
                    while !request.ends_with(b"\r\n\r\n") {
                        if stream.read_exact(&mut byte).await.is_err() {
                            return;
                        }
                        request.push(byte[0]);
                    }
                    let text = String::from_utf8_lossy(&request);
                    let Some(key) = text.lines().find_map(|line| {
                        line.split_once(':').and_then(|(name, value)| {
                            name.eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| value.trim().to_owned())
                        })
                    }) else {
                        return;
                    };
                    let response = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                        cdp::accept_key(&key)
                    );
                    if stream.write_all(response.as_bytes()).await.is_err() {
                        return;
                    }
                    while let Ok(Some(frame)) = cdp::read_frame(&mut stream).await {
                        if frame.opcode == 0x8 {
                            break;
                        }
                        if frame.opcode != 0x1 {
                            continue;
                        }
                        let Ok(message) = serde_json::from_slice::<Value>(&frame.payload) else {
                            continue;
                        };
                        let id = message.get("id").cloned().unwrap_or(Value::Null);
                        let (mut reply, events) = handler(&message);
                        reply["id"] = id;
                        for event in events {
                            let _ = stream
                                .write_all(&cdp::encode_frame(
                                    0x1,
                                    event.to_string().as_bytes(),
                                    false,
                                ))
                                .await;
                        }
                        let _ = stream
                            .write_all(&cdp::encode_frame(0x1, reply.to_string().as_bytes(), false))
                            .await;
                    }
                });
            }
        });
        (format!("ws://{address}/devtools/browser/test"), task)
    }

    fn form_point() -> Value {
        json!("{\"x\":120.5,\"y\":40}")
    }

    fn read_value(password: &str, username: &str, origin: &str) -> Value {
        json!(json!({"password": password, "username": username, "origin": origin}).to_string())
    }

    #[test]
    fn pure_helpers_parse_and_enforce_origin_and_account_identity() {
        assert_eq!(parse_field_point(&form_point()), Some((120.5, 40.0)));
        assert!(parse_field_point(&json!("")).is_none());
        assert!(parse_field_point(&json!({"x": "bad", "y": 1})).is_none());
        let read = parse_autofill_read(&read_value(
            "pw",
            "alice@example.com",
            "https://Example.com",
        ))
        .unwrap();
        assert_eq!(read.password, "pw");
        assert_eq!(
            verify_autofill_read(&read, "https://example.com:443", "alice@example.com").as_deref(),
            Some("pw")
        );
        assert!(
            verify_autofill_read(&read, "https://other.example", "alice@example.com").is_none()
        );
        assert!(verify_autofill_read(&read, "https://example.com", "bob@example.com").is_none());
        // Blank saved username is an exact identity, not a wildcard.
        let named = parse_autofill_read(&read_value("pw", "alice", "https://example.com")).unwrap();
        assert!(verify_autofill_read(&named, "https://example.com", "").is_none());
        let blank = parse_autofill_read(&read_value("pw", "", "https://example.com")).unwrap();
        assert_eq!(
            verify_autofill_read(&blank, "https://example.com", "").as_deref(),
            Some("pw")
        );
        assert!(!same_origin("", "https://example.com"));
    }

    #[tokio::test]
    async fn resolves_autofilled_password_and_closes_autofill_tab() {
        let closed = Arc::new(AtomicBool::new(false));
        let clicks = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let closed_ref = Arc::clone(&closed);
        let click_ref = Arc::clone(&clicks);
        let (endpoint, server) = spawn_cdp(Arc::new(move |message| {
            let method = message["method"].as_str().unwrap_or("");
            let result = match method {
                "Target.createTarget" => json!({"targetId": "tab-login"}),
                "Target.attachToTarget" => json!({"sessionId": "s-login"}),
                "Target.closeTarget" => {
                    closed_ref.store(true, Ordering::SeqCst);
                    json!({"success": true})
                }
                "Runtime.evaluate" => {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    if expression.contains("password: pw ?") {
                        json!({"result": {"value": read_value(
                            "s3cret-pw",
                            "alice@example.com",
                            "https://example.com"
                        ), "type": "string"}})
                    } else if expression.contains("getBoundingClientRect")
                        && expression.contains("pwFields")
                    {
                        json!({"result": {"value": form_point(), "type": "string"}})
                    } else {
                        json!({"result": {"value": null, "type": "undefined"}})
                    }
                }
                "Input.dispatchMouseEvent" => {
                    click_ref.lock().unwrap().push(message["params"].clone());
                    json!({})
                }
                _ => json!({}),
            };
            (json!({"result": result}), Vec::new())
        }))
        .await;
        let password = resolve_login_password_with(
            &endpoint,
            "https://example.com/login",
            "https://example.com",
            "alice@example.com",
            &LoginAutofillConfig {
                poll_interval: Duration::from_millis(1),
                ..LoginAutofillConfig::default()
            },
            None,
        )
        .await;
        assert_eq!(password.as_deref(), Some("s3cret-pw"));
        assert!(closed.load(Ordering::SeqCst));
        let dispatch = clicks.lock().unwrap();
        assert_eq!(dispatch.len(), 2);
        assert_eq!(dispatch[0]["type"], "mousePressed");
        assert_eq!(dispatch[1]["type"], "mouseReleased");
        assert_eq!(dispatch[0]["x"], 120.5);
        server.abort();
    }

    #[tokio::test]
    async fn refuses_redirected_origin_and_mismatched_account_and_closes_tab() {
        let closed = Arc::new(AtomicBool::new(false));
        let closed_ref = Arc::clone(&closed);
        let (endpoint, server) = spawn_cdp(Arc::new(move |message| {
            let method = message["method"].as_str().unwrap_or("");
            let result = match method {
                "Target.createTarget" => json!({"targetId": "tab-login"}),
                "Target.attachToTarget" => json!({"sessionId": "s-login"}),
                "Target.closeTarget" => {
                    closed_ref.store(true, Ordering::SeqCst);
                    json!({"success": true})
                }
                "Runtime.evaluate" => {
                    let expression = message["params"]["expression"].as_str().unwrap_or("");
                    if expression.contains("password: pw ?") {
                        json!({"result": {"value": read_value(
                            "other-pw",
                            "someone-else@example.com",
                            "https://other.example"
                        ), "type": "string"}})
                    } else if expression.contains("getBoundingClientRect") {
                        json!({"result": {"value": form_point(), "type": "string"}})
                    } else {
                        json!({"result": {"value": null, "type": "undefined"}})
                    }
                }
                _ => json!({}),
            };
            (json!({"result": result}), Vec::new())
        }))
        .await;
        let config = LoginAutofillConfig {
            poll_interval: Duration::from_millis(1),
            ..LoginAutofillConfig::default()
        };
        let password = resolve_login_password_with(
            &endpoint,
            "https://example.com/login",
            "https://example.com",
            "alice@example.com",
            &config,
            None,
        )
        .await;
        assert!(password.is_none());
        assert!(closed.load(Ordering::SeqCst));
        server.abort();
    }

    #[tokio::test]
    async fn times_out_when_no_form_renders_and_still_closes_tab() {
        let closed = Arc::new(AtomicBool::new(false));
        let closed_ref = Arc::clone(&closed);
        let (endpoint, server) = spawn_cdp(Arc::new(move |message| {
            let method = message["method"].as_str().unwrap_or("");
            let result = match method {
                "Target.createTarget" => json!({"targetId": "tab-login"}),
                "Target.attachToTarget" => json!({"sessionId": "s-login"}),
                "Target.closeTarget" => {
                    closed_ref.store(true, Ordering::SeqCst);
                    json!({"success": true})
                }
                "Runtime.evaluate" => json!({"result": {"value": "", "type": "string"}}),
                _ => json!({}),
            };
            (json!({"result": result}), Vec::new())
        }))
        .await;
        let password = resolve_login_password_with(
            &endpoint,
            "https://example.com/login",
            "https://example.com",
            "alice@example.com",
            &LoginAutofillConfig::immediate(),
            None,
        )
        .await;
        assert!(password.is_none());
        assert!(closed.load(Ordering::SeqCst));
        server.abort();
    }
}
