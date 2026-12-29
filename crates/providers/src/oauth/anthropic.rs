//! Anthropic OAuth: the Hermes-native PKCE login, its token refresh, and Claude Code's own
//! credential store, as upstream `agent/anthropic_credentials.py`.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::AuthError;
use crate::pool::{AUTH_TYPE_OAUTH, Credential};

pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// `platform.claude.com` is the live token host; `console.anthropic.com` is kept as a fallback.
pub const TOKEN_URLS: [&str; 2] = [
    "https://platform.claude.com/v1/oauth/token",
    "https://console.anthropic.com/v1/oauth/token",
];
/// Anthropic 429s token requests whose user agent starts with `claude-code/`.
const TOKEN_USER_AGENT: &str = "axios/1.7.9";
pub const REDIRECT_URI: &str = "https://console.anthropic.com/oauth/code/callback";
pub const SCOPES: &str = "org:create_api_key user:profile user:inference";
pub const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
/// `source` of a pool entry minted by [`login`] (`manual:hermes_pkce`).
pub const PKCE_SOURCE: &str = "manual:hermes_pkce";
pub const API_BASE_URL: &str = "https://api.anthropic.com";
const DEAD_CODES: [&str; 3] = ["invalid_grant", "invalid_token", "refresh_token_reused"];

/// A token endpoint answer as `_oauth_token_state` shapes it.
#[derive(Clone, Debug, PartialEq)]
pub struct TokenState {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_ms: i64,
    pub scopes: Vec<String>,
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[((value >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// 256 bits from the OS random source (`secrets.token_bytes(32)`).
fn random_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("operating system randomness");
    bytes
}

/// `_generate_pkce`: (verifier, S256 challenge).
pub fn generate_pkce() -> (String, String) {
    let verifier = base64url(&random_bytes());
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// The authorize link `run_hermes_oauth_login_pure` prints.
pub fn authorize_url(challenge: &str, state: &str) -> String {
    let mut url = reqwest::Url::parse(AUTHORIZE_URL).expect("static URL");
    url.query_pairs_mut()
        .append_pair("code", "true")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", SCOPES)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url.into()
}

fn failure(message: impl Into<String>) -> AuthError {
    AuthError {
        message: message.into(),
        code: None,
        terminal: false,
    }
}

/// `_post_oauth_token`: POST to each endpoint in order; a dead grant stops the walk.
async fn post_token(urls: &[String], body: &Value, what: &str) -> Result<Value, AuthError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(TOKEN_USER_AGENT)
        .build()
        .map_err(|error| failure(error.to_string()))?;
    let mut last = failure(format!("Anthropic token {what} failed"));
    for url in urls {
        let response = match client.post(url).json(body).send().await {
            Ok(response) => response,
            Err(error) => {
                last = failure(error.without_url().to_string());
                continue;
            }
        };
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if status.is_success() {
            return serde_json::from_str(&text)
                .map_err(|_| failure(format!("Anthropic token {what} returned invalid JSON")));
        }
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let code = payload["error"].as_str().unwrap_or_default().to_owned();
        let description = payload["error_description"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let terminal = matches!(status.as_u16(), 400 | 401) && DEAD_CODES.contains(&code.as_str());
        last = AuthError {
            message: format!(
                "Anthropic token {what} failed (HTTP {}){}",
                status.as_u16(),
                if description.is_empty() {
                    String::new()
                } else {
                    format!(": {description}")
                }
            ),
            code: (!code.is_empty()).then_some(code),
            terminal,
        };
        if terminal {
            break;
        }
    }
    Err(last)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `_oauth_token_state`: a missing or corrupt `expires_in` counts as 3600 seconds.
pub fn token_state(result: &Value, fallback_refresh: &str) -> TokenState {
    let expires_in = result["expires_in"]
        .as_f64()
        .filter(|value| value.is_finite() && (0.0..=10.0 * 365.0 * 86400.0).contains(value))
        .unwrap_or(3600.0);
    TokenState {
        access_token: result["access_token"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        refresh_token: result["refresh_token"]
            .as_str()
            .unwrap_or(fallback_refresh)
            .to_owned(),
        expires_at_ms: now_ms() + (expires_in * 1000.0) as i64,
        scopes: result["scope"]
            .as_str()
            .map(|scope| scope.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default(),
    }
}

/// `run_hermes_oauth_login_pure`: print the authorize link, read the pasted code from `input`
/// and exchange it at `token_urls`. `Ok(None)` is upstream's "no credentials" (cancelled).
pub async fn login(
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    token_urls: &[String],
    open_browser: bool,
) -> Result<Option<TokenState>, AuthError> {
    let (verifier, challenge) = generate_pkce();
    let state = base64url(&random_bytes());
    let url = authorize_url(&challenge, &state);
    let write = |out: &mut dyn Write, text: &str| {
        let _ = writeln!(out, "{text}");
    };
    write(out, "");
    write(
        out,
        "Authorize Hermes with your Claude Pro/Max subscription.",
    );
    write(out, "");
    write(out, "╭─ Claude Pro/Max Authorization ────────────────────╮");
    write(out, "│                                                   │");
    write(out, "│  Open this link in your browser:                  │");
    write(out, "╰───────────────────────────────────────────────────╯");
    write(out, "");
    write(out, &format!("  {url}"));
    write(out, "");
    if open_browser && super::open_browser(&url) {
        write(out, "  (Browser opened automatically)");
    }
    write(
        out,
        "\nAfter authorizing, you'll see a code. Paste it below.\n",
    );
    let _ = write!(out, "Authorization code: ");
    let _ = out.flush();
    let mut line = String::new();
    if input.read_line(&mut line).unwrap_or(0) == 0 {
        return Ok(None);
    }
    let pasted = line.trim();
    if pasted.is_empty() {
        write(out, "No code entered.");
        return Ok(None);
    }
    let mut parts = pasted.split('#');
    let code = parts.next().unwrap_or_default();
    let received_state = parts.next().unwrap_or_default();
    if received_state != state {
        // CSRF guard (RFC 6749 section 10.12).
        return Ok(None);
    }
    let body = json!({
        "grant_type": "authorization_code", "client_id": CLIENT_ID, "code": code,
        "state": received_state, "redirect_uri": REDIRECT_URI, "code_verifier": verifier,
    });
    let result = match post_token(token_urls, &body, "exchange").await {
        Ok(result) => result,
        Err(error) => {
            write(out, &format!("Token exchange failed: {error}"));
            return Ok(None);
        }
    };
    if result["access_token"].as_str().is_none_or(str::is_empty) {
        write(out, "No access token in response.");
        return Ok(None);
    }
    Ok(Some(token_state(&result, "")))
}

/// The pool entry a PKCE login mints (`_OAUTH_ADD_SPECS["anthropic"]`).
pub fn pool_credential(state: &TokenState, label: String) -> Credential {
    let mut credential = Credential::api_key(label, state.access_token.clone(), None);
    credential.auth_type = AUTH_TYPE_OAUTH.to_owned();
    credential.source = PKCE_SOURCE.to_owned();
    credential.base_url = Some(API_BASE_URL.to_owned());
    apply_state(&mut credential, state);
    credential
}

fn apply_state(credential: &mut Credential, state: &TokenState) {
    credential.access_token.clone_from(&state.access_token);
    credential.refresh_token = Some(state.refresh_token.clone());
    credential.expires_at =
        chrono::DateTime::from_timestamp_millis(state.expires_at_ms).map(|at| at.to_rfc3339());
    credential
        .extra
        .insert("expires_at_ms".to_owned(), Value::from(state.expires_at_ms));
}

pub fn is_pkce_credential(credential: &Credential) -> bool {
    credential.auth_type == AUTH_TYPE_OAUTH
        && matches!(credential.source.as_str(), PKCE_SOURCE | "hermes_pkce")
        && credential
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
}

/// Whether a pool credential is a borrowed Claude Code login (`source: claude_code`).
pub fn is_claude_code_credential(credential: &Credential) -> bool {
    credential.auth_type == AUTH_TYPE_OAUTH
        && credential.source == "claude_code"
        && credential
            .refresh_token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
}

/// The refreshed credential's `expires_at_ms` (extra field first, else ISO `expires_at`).
pub fn credential_expires_at_ms(credential: &Credential) -> Option<i64> {
    if let Some(value) = credential.extra.get("expires_at_ms") {
        if let Some(millis) = value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        {
            return Some(millis);
        }
    }
    credential.expires_at.as_deref().and_then(|text| {
        chrono::DateTime::parse_from_rfc3339(&text.replace(' ', "T"))
            .ok()
            .map(|at| at.timestamp_millis())
    })
}

/// Commitment of a rotated Claude Code login into `<dir>/.credentials.json`, preserving the
/// metadata Claude Code stores beside the token triple (subscriptionType / rateLimitTier /
/// account ids / scopes). Returns the written path.
pub fn write_claude_code_credentials_at(path: &Path, state: &TokenState) -> Result<(), AuthError> {
    let _lock = crate::auth_store::AuthStoreLock::acquire_path(path).ok();
    let mut existing: Value = if path.exists() {
        let text = std::fs::read_to_string(path).map_err(|error| {
            failure(format!(
                "Failed to read Claude Code credentials at {}: {error}",
                path.display()
            ))
        })?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        serde_json::from_str(text).map_err(|_| {
            failure(format!(
                "Claude Code credentials at {} are not valid JSON.",
                path.display()
            ))
        })?
    } else {
        json!({})
    };
    let root = existing.as_object_mut().ok_or_else(|| {
        failure(format!(
            "Claude Code credentials at {} are not a JSON object.",
            path.display()
        ))
    })?;
    let mut oauth = root
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    oauth.remove("refreshTokenExpiresAt");
    oauth.insert(
        "accessToken".to_owned(),
        Value::String(state.access_token.clone()),
    );
    oauth.insert(
        "refreshToken".to_owned(),
        Value::String(state.refresh_token.clone()),
    );
    oauth.insert("expiresAt".to_owned(), json!(state.expires_at_ms));
    if !state.scopes.is_empty() {
        oauth.insert("scopes".to_owned(), json!(state.scopes));
    }
    root.insert("claudeAiOauth".to_owned(), Value::Object(oauth));
    super::store::write_private_json(path, &existing)
        .map_err(|error| failure(format!("Failed to write Claude Code credentials: {error}")))
}

/// Commit a rotated Claude Code pool credential to `$CLAUDE_CONFIG_DIR/.credentials.json` (or
/// `~/.claude/.credentials.json`), preserving the Claude Code metadata beside the token triple.
pub fn write_claude_code_credentials(
    state: &TokenState,
    spent_refresh_token: &str,
) -> Result<(), AuthError> {
    let _ = spent_refresh_token;
    let path = claude_code_credentials_path().ok_or_else(|| {
        failure("Could not resolve the Claude Code credentials path (HOME is unset).")
    })?;
    write_claude_code_credentials_at(&path, state)
}

/// Commit a rotated Hermes PKCE login to `<profile_root>/.anthropic_oauth.json`.
pub fn write_hermes_pkce_credentials(
    profile_root: &Path,
    state: &TokenState,
) -> Result<(), AuthError> {
    let path = profile_root.join(".anthropic_oauth.json");
    let _lock = crate::auth_store::AuthStoreLock::acquire_path(&path).ok();
    let payload = json!({
        "accessToken": state.access_token,
        "refreshToken": state.refresh_token,
        "expiresAt": state.expires_at_ms,
    });
    super::store::write_private_json(&path, &payload).map_err(|error| {
        failure(format!(
            "Failed to write Hermes Anthropic OAuth credentials: {error}"
        ))
    })
}

fn token_urls() -> Vec<String> {
    match hermes_config::credentials::get("HERMES_ANTHROPIC_OAUTH_TOKEN_URL") {
        Some(url) if !url.trim().is_empty() => vec![url],
        _ => TOKEN_URLS.iter().map(|url| (*url).to_owned()).collect(),
    }
}

/// The token endpoints (`HERMES_ANTHROPIC_OAUTH_TOKEN_URL` overrides them for loopback runs).
pub fn default_token_urls() -> Vec<String> {
    token_urls()
}

/// `refresh_anthropic_oauth_pure` for a pool entry.
pub async fn refresh_with(
    credential: &Credential,
    urls: &[String],
) -> Result<Credential, AuthError> {
    let refresh = credential.refresh_token.clone().unwrap_or_default();
    let body =
        json!({"grant_type": "refresh_token", "refresh_token": refresh, "client_id": CLIENT_ID});
    let result = post_token(urls, &body, "refresh").await?;
    if result["access_token"].as_str().is_none_or(str::is_empty) {
        return Err(failure(
            "Anthropic refresh response was missing access_token",
        ));
    }
    let state = token_state(&result, &refresh);
    let mut updated = credential.clone();
    apply_state(&mut updated, &state);
    updated.last_refresh = Some(chrono::Utc::now().to_rfc3339());
    updated.last_status = None;
    updated.last_status_at = None;
    updated.last_error_code = None;
    updated.last_error_reason = None;
    updated.last_error_message = None;
    updated.last_error_reset_at = None;
    Ok(updated)
}

pub async fn refresh_credential(credential: &Credential) -> Result<Credential, AuthError> {
    refresh_with(credential, &token_urls()).await
}

/// A Claude Code login record (`_claude_oauth_record`).
#[derive(Clone, Debug)]
pub struct ClaudeCodeCredentials {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at_ms: i64,
    pub source: &'static str,
}

impl ClaudeCodeCredentials {
    /// `is_claude_code_token_valid`: non-expired with a 60 second buffer; no expiry = managed key.
    pub fn is_valid(&self) -> bool {
        if self.expires_at_ms == 0 {
            return !self.access_token.is_empty();
        }
        now_ms() < self.expires_at_ms - 60_000
    }
}

/// `claude_code_credentials_path`: `$CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn claude_code_credentials_path() -> Option<PathBuf> {
    let root = match hermes_config::credentials::get("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.trim().is_empty() => PathBuf::from(dir.trim()),
        _ => PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?)
            .join(".claude"),
    };
    Some(root.join(".credentials.json"))
}

fn record(data: &Value, source: &'static str) -> Option<ClaudeCodeCredentials> {
    let oauth = data.get("claudeAiOauth")?;
    let access = oauth.get("accessToken")?.as_str()?.trim();
    if access.is_empty() {
        return None;
    }
    let expires = match oauth.get("expiresAt") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
            .map_or(-1, |n| (n as i64).max(1)),
    };
    Some(ClaudeCodeCredentials {
        access_token: access.to_owned(),
        refresh_token: oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned),
        expires_at_ms: expires,
        source,
    })
}

/// `_read_claude_code_credentials_from_file`.
pub fn read_credentials_file(path: &Path) -> Option<ClaudeCodeCredentials> {
    let data: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    record(&data, "claude_code_credentials_file")
}

#[cfg(target_os = "macos")]
fn read_keychain() -> Option<ClaudeCodeCredentials> {
    let output = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .output()
        .ok()?;
    let data: Value = serde_json::from_slice(&output.stdout).ok()?;
    record(&data, "macos_keychain")
}

#[cfg(not(target_os = "macos"))]
fn read_keychain() -> Option<ClaudeCodeCredentials> {
    None
}

/// `adopt_external_logins_enabled`: `auth.adopt_external_logins` of the active profile (default true).
fn adopt_external_logins() -> bool {
    let Some(root) = hermes_config::credentials::active_root() else {
        return true;
    };
    hermes_config::profile_config::read_config(&root)
        .ok()
        .and_then(|text| hermes_config::document::parse_document(&text).ok())
        .and_then(|config| config["auth"]["adopt_external_logins"].as_bool())
        .unwrap_or(true)
}

/// `read_claude_code_credentials`: the keychain and file logins; with both, the only valid one,
/// else the later expiry. `None` when `auth.adopt_external_logins` is off.
pub fn read_claude_code_credentials() -> Option<ClaudeCodeCredentials> {
    if !adopt_external_logins() {
        return None;
    }
    let keychain = read_keychain();
    let file = claude_code_credentials_path().and_then(|path| read_credentials_file(&path));
    match (keychain, file) {
        (Some(kc), Some(file)) => {
            if kc.is_valid() != file.is_valid() {
                Some(if kc.is_valid() { kc } else { file })
            } else if kc.expires_at_ms >= file.expires_at_ms {
                Some(kc)
            } else {
                Some(file)
            }
        }
        (kc, file) => kc.or(file),
    }
}

#[cfg(test)]
mod tests;
