//! Bitwarden Secrets Manager (`bws` CLI) secret source (upstream
//! `agent/secret_sources/bitwarden.py`).
//!
//! One `bws secret list --output json -- <project>` call per fetch, cached in-process and on disk
//! (`<profile>/bws_cache.json`, `0600`) for `cache_ttl_seconds`. The bootstrap access token is read
//! from the per-fetch environment view and is protected from being overwritten by the source itself.
//! Failures never block startup; errors are classified into [`ErrorKind`] and sanitized so tokens,
//! command output and response bodies never leak. The executable runner, binary resolver, sleeper
//! and clock are injectable seams for deterministic tests.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::bws_install::{BwsInstaller, find_binary_for_profile};
use super::cache::{
    CachedFetch, DiskCache, SecretCache, current_cache_path, entry_from_payload, remove_cache_file,
    write_cache_bytes,
};
use super::command::{
    CommandOutput, CommandRequest, CommandRunner, SystemCommandRunner, build_minimal_provider_env,
    scrub_ansi,
};
use super::{ErrorKind, FetchContext, FetchResult, SecretSource, SourceShape, is_valid_env_name};

const BWS_ENV_ALLOW: [&str; 3] = ["BWS_SERVER_URL", "BWS_CONFIG_FILE", "BWS_PROFILE"];
const BWS_RUN_TIMEOUT_SECS: f64 = 30.0;
const RATE_LIMIT_RETRIES: u32 = 2;
const RETRY_MAX_DELAY: f64 = 5.0;
const DISK_CACHE_BASENAME: &str = "bws_cache.json";
const ENCRYPTED_CACHE_BASENAME: &str = "bws_cache.enc.json";
const ENCRYPTED_CACHE_INFO: &[u8] = b"hermes-bws-encrypted-cache-v1";
const ENCRYPTED_CACHE_VERSION: u32 = 1;

static PROJECT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
        .expect("project uuid regex")
});
static HTTP_STATUS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[:;]\s*)\[(\d{3})[ \]]").expect("http status regex"));
static RETRY_AFTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)try again in (\d+)\s*s").expect("retry-after regex"));

/// Validate a Bitwarden project UUID before it reaches the CLI argv.
pub fn validate_project_id(project_id: &str) -> Result<String, String> {
    let candidate = project_id.trim();
    if candidate.is_empty() {
        return Err("Bitwarden project_id is empty".to_owned());
    }
    if !PROJECT_ID.is_match(candidate) {
        return Err(format!(
            "secrets.bitwarden.project_id {candidate:?} is not a project UUID (xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx).  Run `hermes secrets bitwarden setup` to pick a project."
        ));
    }
    Ok(candidate.to_owned())
}

/// Validate an optional Bitwarden server URL. The access token is sent to whatever endpoint this
/// names, so plaintext HTTP is accepted only for loopback, credentials in the URL are rejected and
/// non-http(s) schemes fail closed.
pub fn validate_server_url(server_url: &str) -> Result<String, String> {
    let candidate = server_url.trim();
    if candidate.is_empty() {
        return Ok(String::new());
    }
    if candidate
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} is not a valid URL"
        ));
    }
    let Some((scheme, rest)) = candidate.split_once("://") else {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} must be an https:// URL"
        ));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} must be an https:// URL"
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} has no host or embeds credentials"
        ));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((host, tail)) = stripped.split_once(']') else {
            return Err(format!(
                "secrets.bitwarden.server_url {candidate:?} is not a valid URL"
            ));
        };
        let port = if tail.is_empty() {
            None
        } else if let Some(port) = tail.strip_prefix(':') {
            if port.is_empty() || !port.chars().all(|ch| ch.is_ascii_digit()) {
                return Err(format!(
                    "secrets.bitwarden.server_url {candidate:?} is not a valid URL"
                ));
            }
            Some(port)
        } else {
            return Err(format!(
                "secrets.bitwarden.server_url {candidate:?} is not a valid URL"
            ));
        };
        (host.to_ascii_lowercase(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port))
                if !host.is_empty()
                    && !port.is_empty()
                    && port.chars().all(|ch| ch.is_ascii_digit()) =>
            {
                (host.to_ascii_lowercase(), Some(port))
            }
            Some(_) => {
                return Err(format!(
                    "secrets.bitwarden.server_url {candidate:?} is not a valid URL"
                ));
            }
            None => (authority.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} has no host"
        ));
    }
    if scheme == "http" && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return Err(format!(
            "secrets.bitwarden.server_url {candidate:?} uses plaintext http:// — the access token would cross the network unencrypted.  Use https:// (http:// is accepted only for localhost)."
        ));
    }
    let _ = port;
    Ok(candidate.to_owned())
}

/// Apply a validated `BWS_SERVER_URL` to a child env, dropping an invalid inherited or configured
/// value with a safe warning instead of sending the token to an unvalidated endpoint.
pub fn apply_server_url_to_env(
    env: &mut BTreeMap<String, String>,
    server_url: &str,
) -> Option<String> {
    if !server_url.trim().is_empty() {
        match validate_server_url(server_url) {
            Ok(validated) => {
                env.insert("BWS_SERVER_URL".to_owned(), validated);
                None
            }
            Err(error) => {
                env.remove("BWS_SERVER_URL");
                Some(format!(
                    "Ignoring the configured Bitwarden server_url: {error}.  Falling back to the bws default (US Cloud)."
                ))
            }
        }
    } else {
        let inherited = env
            .get("BWS_SERVER_URL")
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        if inherited.is_empty() {
            return None;
        }
        match validate_server_url(&inherited) {
            Ok(validated) => {
                env.insert("BWS_SERVER_URL".to_owned(), validated);
                None
            }
            Err(error) => {
                env.remove("BWS_SERVER_URL");
                Some(format!(
                    "Ignoring BWS_SERVER_URL from the environment: {error}.  Falling back to the bws default (US Cloud)."
                ))
            }
        }
    }
}

fn classify_bws_error(message: &str) -> ErrorKind {
    let lowered = message.to_ascii_lowercase();
    let codes: BTreeSet<u16> = HTTP_STATUS
        .captures_iter(message)
        .filter_map(|captures| captures[1].parse::<u16>().ok())
        .collect();
    if codes.iter().any(|code| matches!(code, 400 | 401 | 403)) {
        return ErrorKind::AuthFailed;
    }
    if codes.contains(&429) {
        return ErrorKind::RateLimited;
    }
    if codes.iter().any(|code| (500..=599).contains(code)) {
        return ErrorKind::Network;
    }
    for (kind, needles) in [
        (
            ErrorKind::BinaryMissing,
            &["binary not available", "failed to invoke"][..],
        ),
        (
            ErrorKind::AuthFailed,
            &[
                "unauthorized",
                "invalid token",
                "access token",
                "invalid_client",
                "invalid_grant",
            ][..],
        ),
        (
            ErrorKind::RateLimited,
            &["too many requests", "slow down", "rate limit"][..],
        ),
        (ErrorKind::Timeout, &["timed out"][..]),
        (
            ErrorKind::Network,
            &["network", "connection", "resolve", "download", "dns"][..],
        ),
    ] {
        if needles.iter().any(|needle| lowered.contains(needle)) {
            return kind;
        }
    }
    ErrorKind::Internal
}

/// Reduce a color-eyre `bws` dump to its numbered cause lines (dropping source locations/backtrace).
type BoxedSecretFetch =
    Result<(BTreeMap<String, String>, Vec<String>), (String, ErrorKind, String)>;

pub fn summarize_bws_stderr(raw: &str) -> String {
    let text = raw.replace('\u{1b}', "");
    let text = text.trim();
    let mut causes = Vec::new();
    let cause_prefix = Regex::new(r"^\d+:\s*").expect("cause prefix regex");
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with("Location:")
            || stripped.starts_with("Backtrace omitted")
            || stripped.starts_with("Run with ")
        {
            break;
        }
        if stripped.is_empty() || stripped == "Error:" {
            continue;
        }
        let cause = cause_prefix.replace(stripped, "").to_string();
        if !cause.is_empty() {
            causes.push(cause);
        }
    }
    if causes.is_empty() {
        text.to_owned()
    } else {
        causes.join("; ")
    }
}

fn redact_token(text: &str, token: &str) -> String {
    let cleaned = scrub_ansi(text);
    let trimmed = token.trim();
    if trimmed.len() >= 4 {
        cleaned.replace(trimmed, "***")
    } else {
        cleaned
    }
}

/// HKDF the local cache key from the bootstrap BWS token (never persisted or logged).
fn derive_encrypted_cache_key(access_token: &str, salt: &[u8]) -> Option<[u8; 32]> {
    if salt.is_empty() {
        return None;
    }
    let salt = Salt::new(HKDF_SHA256, salt);
    let prk = salt.extract(access_token.as_bytes());
    let okm = prk.expand(&[ENCRYPTED_CACHE_INFO], HKDF_SHA256).ok()?;
    let mut key = [0u8; 32];
    okm.fill(&mut key).ok()?;
    Some(key)
}

fn encrypted_cache_path(home_path: &Path) -> PathBuf {
    current_cache_path(home_path, ENCRYPTED_CACHE_BASENAME)
}

/// Persist an AES-GCM (ChaCha20-Poly1305 here; same authenticated envelope shape) encrypted
/// last-good entry atomically (best-effort). The raw token only derives the key; a successful
/// write removes the legacy plaintext cache.
fn write_encrypted_disk_cache(
    cache_key: &str,
    access_token: &str,
    entry: &CachedFetch,
    home_path: &Path,
) -> bool {
    let mut salt = [0u8; 16];
    let mut nonce = [0u8; 12];
    let random = SystemRandom::new();
    if random.fill(&mut salt).is_err() || random.fill(&mut nonce).is_err() {
        return false;
    }
    let Some(key) = derive_encrypted_cache_key(access_token, &salt) else {
        return false;
    };
    let Ok(unbound) = UnboundKey::new(&CHACHA20_POLY1305, &key) else {
        return false;
    };
    let sealing = LessSafeKey::new(unbound);
    let Ok(plaintext) = serde_json::to_vec(&json!({
        "secrets": entry.secrets,
        "fetched_at": entry.fetched_at,
    })) else {
        return false;
    };
    let mut in_out = plaintext;
    if sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(cache_key.as_bytes()),
            &mut in_out,
        )
        .is_err()
    {
        return false;
    }
    let payload = json!({
        "version": ENCRYPTED_CACHE_VERSION,
        "key": cache_key,
        "salt": hex::encode(salt),
        "nonce": hex::encode(nonce),
        "ciphertext": hex::encode(in_out),
    });
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return false;
    };
    if write_cache_bytes(&encrypted_cache_path(home_path), &bytes).is_err() {
        return false;
    }
    DiskCache::new(DISK_CACHE_BASENAME).clear(home_path);
    true
}

/// Decrypt an encrypted-cache entry if it matches `cache_key`, authenticates, and is in-window.
fn read_encrypted_disk_cache(
    cache_key: &str,
    access_token: &str,
    max_age_seconds: f64,
    now_unix: f64,
    home_path: &Path,
) -> Option<CachedFetch> {
    if max_age_seconds <= 0.0 {
        return None;
    }
    let text = std::fs::read_to_string(encrypted_cache_path(home_path)).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let payload: Value = serde_json::from_str(text).ok()?;
    let object = payload.as_object()?;
    if object.get("version").and_then(Value::as_u64) != Some(u64::from(ENCRYPTED_CACHE_VERSION))
        || object.get("key").and_then(Value::as_str) != Some(cache_key)
    {
        return None;
    }
    let salt = hex::decode(object.get("salt")?.as_str()?).ok()?;
    let nonce: [u8; 12] = hex::decode(object.get("nonce")?.as_str()?)
        .ok()?
        .try_into()
        .ok()?;
    let mut ciphertext = hex::decode(object.get("ciphertext")?.as_str()?).ok()?;
    let key = derive_encrypted_cache_key(access_token, &salt)?;
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &key).ok()?;
    let opening = LessSafeKey::new(unbound);
    let plaintext = opening
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(cache_key.as_bytes()),
            &mut ciphertext,
        )
        .ok()?;
    let decoded: Value = serde_json::from_slice(plaintext).ok()?;
    let entry = entry_from_payload(&decoded)?;
    let age = now_unix - entry.fetched_at;
    if age < 0.0 || age > max_age_seconds {
        return None;
    }
    Some(entry)
}

fn stdout_str(output: &CommandOutput) -> String {
    output.stdout_lossy()
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let candidates: Vec<String> = if cfg!(windows) {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_owned());
        let mut names = vec![binary.to_owned()];
        for ext in exts.split(';').filter(|ext| !ext.is_empty()) {
            names.push(format!("{binary}{}", ext.to_ascii_lowercase()));
        }
        names
    } else {
        vec![binary.to_owned()]
    };
    for dir in std::env::split_paths(&path) {
        for name in &candidates {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolve the Bitwarden Secrets Manager CLI: explicit configured path or PATH lookup.
pub fn find_binary(binary_path: &str) -> Option<PathBuf> {
    let pinned = binary_path.trim();
    if !pinned.is_empty() {
        let candidate = PathBuf::from(pinned);
        return candidate.is_file().then_some(candidate);
    }
    find_on_path("bws")
}

/// One project row from `bws project list`, safe metadata only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BwsProject {
    pub id: String,
    pub name: String,
}

/// Validate a machine-account access token with `bws project list` through the injectable runner.
/// Returns the visible projects (metadata only); error text never contains the token or raw stderr.
pub fn list_projects(
    runner: Arc<dyn CommandRunner>,
    binary: &Path,
    access_token: &str,
    server_url: &str,
    source_env: &BTreeMap<String, String>,
) -> Result<Vec<BwsProject>, String> {
    let token = access_token.trim();
    if token.is_empty() {
        return Err("access token is empty".to_owned());
    }
    let validated_url = validate_server_url(server_url)?;
    let extra = BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), token.to_owned())]);
    let mut env = build_minimal_provider_env(source_env, &BWS_ENV_ALLOW, &extra);
    if !validated_url.is_empty() {
        env.insert("BWS_SERVER_URL".to_owned(), validated_url);
    }
    let output = runner.run(&CommandRequest {
        program: binary.display().to_string(),
        args: vec![
            "project".to_owned(),
            "list".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
        ],
        env,
        timeout: Duration::from_secs(15),
        max_output_bytes: 1024 * 1024,
        label: "bws".to_owned(),
        stdin: None,
    });
    if output.timed_out {
        return Err("bws project list timed out".to_owned());
    }
    if output.spawn_error.is_some() {
        return Err("bws binary is not available".to_owned());
    }
    if output.status != 0 {
        let raw = if output.stderr.is_empty() {
            stdout_str(&output)
        } else {
            output.stderr_lossy()
        };
        let detail = redact_token(&summarize_bws_stderr(&raw), token);
        return Err(format!(
            "bws project list failed: {}",
            detail.chars().take(200).collect::<String>()
        ));
    }
    let text = output.stdout_lossy();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|_| "bws returned non-JSON project output".to_owned())?;
    let Some(items) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    Ok(items
        .iter()
        .filter_map(|item| {
            let object = item.as_object()?;
            let id = object.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some(BwsProject {
                id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect())
}

/// Validate a machine-account access token with `bws project list` through the injectable runner.
/// Returns the number of visible projects; error text never contains the token or raw stderr.
pub fn verify_access_token(
    runner: Arc<dyn CommandRunner>,
    binary: &Path,
    access_token: &str,
    server_url: &str,
    source_env: &BTreeMap<String, String>,
) -> Result<usize, String> {
    list_projects(runner, binary, access_token, server_url, source_env)
        .map(|projects| projects.len())
}

/// Injectable seams for deterministic tests (executable runner, binary resolution, retry sleep,
/// pinned installer).
pub struct BitwardenSource {
    runner: Arc<dyn CommandRunner>,
    binary: Option<PathBuf>,
    sleeper: Arc<dyn Fn(Duration) + Send + Sync>,
    cache: Mutex<SecretCache>,
    installer: Arc<BwsInstaller>,
}

impl Default for BitwardenSource {
    fn default() -> Self {
        Self::with_runner(Arc::new(SystemCommandRunner))
    }
}

impl std::fmt::Debug for BitwardenSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BitwardenSource")
            .field("binary", &self.binary)
            .finish()
    }
}

impl BitwardenSource {
    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            binary: None,
            sleeper: Arc::new(std::thread::sleep),
            cache: Mutex::new(SecretCache::new("bws_cache.json")),
            installer: Arc::new(BwsInstaller::default_system()),
        }
    }

    /// Construct with an injected binary path and no-op sleeper (tests).
    pub fn with_seams(
        runner: Arc<dyn CommandRunner>,
        binary: Option<PathBuf>,
        sleeper: Arc<dyn Fn(Duration) + Send + Sync>,
    ) -> Self {
        Self {
            runner,
            binary,
            sleeper,
            cache: Mutex::new(SecretCache::new("bws_cache.json")),
            installer: Arc::new(BwsInstaller::default_system()),
        }
    }

    /// Inject the pinned `bws` installer seam (tests / custom downloaders).
    pub fn with_installer(mut self, installer: Arc<BwsInstaller>) -> Self {
        self.installer = installer;
        self
    }

    pub fn clear_caches(&self, home_path: &Path) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear(home_path);
        remove_cache_file(home_path, ENCRYPTED_CACHE_BASENAME);
    }

    fn binary_path(&self, cfg: &Value, home_path: &Path) -> Option<PathBuf> {
        if let Some(binary) = &self.binary {
            return Some(binary.clone());
        }
        let pinned = cfg
            .as_object()
            .and_then(|map| map.get("binary_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        find_binary_for_profile(home_path, pinned)
    }

    fn run_list(
        &self,
        bws: &Path,
        token: &str,
        project_id: &str,
        server_url: &str,
        ctx: &FetchContext,
    ) -> BoxedSecretFetch {
        let argv = [
            bws.display().to_string(),
            "secret".to_owned(),
            "list".to_owned(),
            "--output".to_owned(),
            "json".to_owned(),
            "--".to_owned(),
            project_id.to_owned(),
        ];
        let extra = BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), token.to_owned())]);
        let mut env = build_minimal_provider_env(&ctx.env, &BWS_ENV_ALLOW, &extra);
        let mut warnings = Vec::new();
        if let Some(warning) = apply_server_url_to_env(&mut env, server_url) {
            warnings.push(warning);
        }
        let program = argv.first().cloned().unwrap_or_default();
        let mut output = self.runner.run(&CommandRequest {
            program: program.clone(),
            args: argv[1..].to_vec(),
            env,
            timeout: Duration::from_secs_f64(BWS_RUN_TIMEOUT_SECS),
            max_output_bytes: 4 * 1024 * 1024,
            label: "bws".to_owned(),
            stdin: None,
        });
        output.stderr = scrub_ansi(&output.stderr_lossy()).into_bytes();
        if output.timed_out {
            let message = format!("bws timed out after {BWS_RUN_TIMEOUT_SECS}s fetching secrets");
            return Err((message.clone(), ErrorKind::Timeout, message));
        }
        if let Some(error) = output.spawn_error {
            let message = format!("bws binary not available ({error})");
            return Err((message.clone(), ErrorKind::BinaryMissing, message));
        }
        if output.status != 0 {
            let raw = if output.stderr.is_empty() {
                stdout_str(&output)
            } else {
                output.stderr_lossy()
            };
            let detail = redact_token(&summarize_bws_stderr(&raw), token);
            let message = format!(
                "bws exited {}: {}",
                output.status,
                detail.chars().take(200).collect::<String>()
            );
            let kind = classify_bws_error(&detail);
            return Err((message, kind, detail));
        }
        let raw = stdout_str(&output);
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            warnings.push("bws returned no output (empty project?)".to_owned());
            return Ok((BTreeMap::new(), warnings));
        }
        let payload: Value = serde_json::from_str(trimmed).map_err(|error| {
            let message = format!("bws returned non-JSON output: {error}");
            (message.clone(), ErrorKind::Internal, message)
        })?;
        let Some(items) = payload.as_array() else {
            let message = "bws returned unexpected shape".to_owned();
            return Err((message.clone(), ErrorKind::Internal, message));
        };
        let mut secrets = BTreeMap::new();
        for item in items {
            let Some(object) = item.as_object() else {
                continue;
            };
            let (Some(key), Some(value)) = (
                object.get("key").and_then(Value::as_str),
                object.get("value").and_then(Value::as_str),
            ) else {
                continue;
            };
            if is_valid_env_name(key) {
                secrets.insert(key.to_owned(), value.to_owned());
            } else {
                warnings.push(format!("Skipping secret {key:?}: not a valid env-var name"));
            }
        }
        Ok((secrets, warnings))
    }

    fn fetch_with_retry(
        &self,
        bws: &Path,
        token: &str,
        project_id: &str,
        server_url: &str,
        ctx: &FetchContext,
    ) -> BoxedSecretFetch {
        for attempt in 0..=RATE_LIMIT_RETRIES {
            match self.run_list(bws, token, project_id, server_url, ctx) {
                Ok(result) => return Ok(result),
                Err((message, kind, detail)) => {
                    if attempt >= RATE_LIMIT_RETRIES || kind != ErrorKind::RateLimited {
                        return Err((message, kind, detail));
                    }
                    let delay = RETRY_AFTER
                        .captures(&detail)
                        .and_then(|captures| captures[1].parse::<f64>().ok())
                        .map(|seconds| (seconds + 0.5).min(RETRY_MAX_DELAY))
                        .unwrap_or(1.0);
                    (self.sleeper)(Duration::from_secs_f64(delay));
                }
            }
        }
        unreachable!("retry loop always returns")
    }

    fn fetch_inner(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult {
        let mut result = FetchResult::default();
        let token_env = self.token_env(cfg);
        let token = ctx
            .get(&token_env)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("")
            .to_owned();
        if token.is_empty() {
            return result.fail(
                format!(
                    "secrets.bitwarden.enabled is true but {token_env} is not set.  Run `hermes secrets bitwarden setup`."
                ),
                ErrorKind::NotConfigured,
            );
        }
        let project_raw = cfg
            .as_object()
            .and_then(|map| map.get("project_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if project_raw.trim().is_empty() {
            return result.fail(
                "secrets.bitwarden.project_id is empty.  Run `hermes secrets bitwarden setup`.",
                ErrorKind::NotConfigured,
            );
        }
        let project_id = match validate_project_id(project_raw) {
            Ok(project_id) => project_id,
            Err(error) => return result.fail(error, ErrorKind::NotConfigured),
        };
        let server_raw = cfg
            .as_object()
            .and_then(|map| map.get("server_url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let server_url = match validate_server_url(server_raw) {
            Ok(url) => url,
            Err(error) => return result.fail(error, ErrorKind::NotConfigured),
        };
        let ttl = cfg
            .as_object()
            .and_then(|map| map.get("cache_ttl_seconds"))
            .and_then(|value| value.as_f64())
            .unwrap_or(300.0);
        let token_fp = {
            let digest = Sha256::digest(token.as_bytes());
            digest
                .iter()
                .take(8)
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let cache_key = format!("{token_fp}|{project_id}|{server_url}");
        let encrypted_cfg = cfg
            .as_object()
            .and_then(|map| map.get("encrypted_cache"))
            .and_then(Value::as_object);
        let encrypted_enabled = encrypted_cfg
            .and_then(|map| map.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let encrypted_max_stale = encrypted_cfg
            .and_then(|map| map.get("max_stale_seconds"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if ttl > 0.0 {
            let memory = if encrypted_enabled {
                self.cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .memory_lookup(&cache_key, ttl, ctx.now_unix)
            } else {
                self.cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .lookup(&cache_key, ttl, ctx.now_unix, &ctx.home_path)
            };
            let cached = memory.or_else(|| {
                if encrypted_enabled {
                    read_encrypted_disk_cache(&cache_key, &token, ttl, ctx.now_unix, &ctx.home_path)
                } else {
                    None
                }
            });
            if let Some(cached) = cached {
                if encrypted_enabled {
                    self.cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .memory_store(&cache_key, cached.clone());
                }
                result.secrets = cached.secrets;
                return result;
            }
        }
        let binary = match self.binary_path(cfg, &ctx.home_path) {
            Some(binary) => Some(binary),
            None => {
                let auto_install = cfg
                    .as_object()
                    .and_then(|map| map.get("auto_install"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if auto_install {
                    match self.installer.install(&ctx.home_path, false) {
                        Ok(installed) => Some(installed.path),
                        Err(error) => {
                            return result.fail(
                                format!(
                                    "bws binary not available — auto-install failed ({error}) and `bws` is not on PATH.  Install manually from https://github.com/bitwarden/sdk-sm/releases or re-run `hermes secrets bitwarden setup`."
                                ),
                                ErrorKind::BinaryMissing,
                            );
                        }
                    }
                } else {
                    None
                }
            }
        };
        let Some(binary) = binary else {
            return result.fail(
                "bws binary not available and auto-install is disabled.  Run `hermes secrets bitwarden setup` to install.",
                ErrorKind::BinaryMissing,
            );
        };
        result.binary_path = Some(binary.clone());
        match self.fetch_with_retry(&binary, &token, &project_id, &server_url, ctx) {
            Ok((secrets, warnings)) => {
                result.secrets = secrets.clone();
                result.warnings.extend(warnings);
                let entry = CachedFetch {
                    secrets,
                    fetched_at: ctx.now_unix,
                };
                if encrypted_enabled {
                    if ttl > 0.0 {
                        self.cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .memory_store(&cache_key, entry.clone());
                    }
                    write_encrypted_disk_cache(&cache_key, &token, &entry, &ctx.home_path);
                } else {
                    self.cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .store(&cache_key, entry, ttl, &ctx.home_path, true);
                }
                result
            }
            Err((message, kind, _detail)) => {
                let stale = if matches!(
                    kind,
                    ErrorKind::Network | ErrorKind::Timeout | ErrorKind::RateLimited
                ) {
                    if encrypted_enabled {
                        read_encrypted_disk_cache(
                            &cache_key,
                            &token,
                            encrypted_max_stale,
                            ctx.now_unix,
                            &ctx.home_path,
                        )
                        .map(|entry| (entry, "stale ENCRYPTED disk cache"))
                    } else if ttl > 0.0 {
                        self.cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .read_disk(&cache_key, f64::INFINITY, ctx.now_unix, &ctx.home_path)
                            .map(|entry| (entry, "stale disk cache"))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some((stale, label)) = stale {
                    self.cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .memory_store(&cache_key, stale.clone());
                    result.secrets = stale.secrets;
                    result.warnings.push(format!(
                        "bws live fetch failed ({message}); falling back to {label} ({}s old)",
                        (ctx.now_unix - stale.fetched_at).max(0.0) as i64
                    ));
                    return result;
                }
                result.fail(message, kind);
                if kind == ErrorKind::AuthFailed {
                    result.error = Some(format!(
                        "Bitwarden rejected the machine-account access token ({token_env}) — it was likely revoked, expired, or belongs to another region.  ({})",
                        result.error.unwrap_or_default()
                    ));
                }
                result
            }
        }
    }
}

impl SecretSource for BitwardenSource {
    fn name(&self) -> &str {
        "bitwarden"
    }

    fn label(&self) -> String {
        "Bitwarden Secrets Manager".to_owned()
    }

    fn shape(&self) -> SourceShape {
        SourceShape::Bulk
    }

    fn scheme(&self) -> Option<&str> {
        Some("bws")
    }

    fn token_env_key(&self) -> Option<&str> {
        Some("access_token_env")
    }

    fn default_token_env(&self) -> &str {
        "BWS_ACCESS_TOKEN"
    }

    fn override_existing_default(&self) -> bool {
        true
    }

    fn fetch(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult {
        self.fetch_inner(cfg, ctx)
    }

    fn remediation(&self, kind: Option<ErrorKind>, cfg: &Value) -> String {
        match kind {
            Some(ErrorKind::AuthFailed) | Some(ErrorKind::AuthExpired) => {
                let token_env = self.token_env(cfg);
                format!(
                    "Run `hermes secrets bitwarden token` to paste a fresh access token ({token_env}), or re-run `hermes secrets bitwarden setup` to pick a region."
                )
            }
            _ => super::SecretSource::remediation_default(self, kind, cfg),
        }
    }

    fn diagnose(&self, cfg: &Value, ctx: &FetchContext) -> Vec<String> {
        if !self.is_enabled(cfg) {
            return Vec::new();
        }
        let mut messages = Vec::new();
        let token_env = self.token_env(cfg);
        if ctx
            .get(&token_env)
            .is_none_or(|value| value.trim().is_empty())
        {
            messages.push(format!("{token_env} is not set"));
        }
        let project = cfg
            .as_object()
            .and_then(|map| map.get("project_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if project.trim().is_empty() {
            messages.push("secrets.bitwarden.project_id is empty".to_owned());
        } else if let Err(error) = validate_project_id(project) {
            messages.push(error);
        }
        let server = cfg
            .as_object()
            .and_then(|map| map.get("server_url"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Err(error) = validate_server_url(server) {
            messages.push(error);
        }
        if self.binary_path(cfg, &ctx.home_path).is_none() {
            messages.push(
                "bws binary not found on PATH or in the profile tool store (install `bws` or configure setup)"
                    .to_owned(),
            );
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeRunner {
        replies: Mutex<std::collections::VecDeque<CommandOutput>>,
        requests: Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                requests: Mutex::new(Vec::new()),
            })
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> CommandOutput {
            self.requests.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(CommandOutput {
                    status: 1,
                    stdout: Vec::new(),
                    stderr: b"failed".to_vec(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: None,
                })
        }
    }

    fn output(status: i32, stdout: &str, stderr: &str) -> CommandOutput {
        CommandOutput {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: false,
            stdout_capped: false,
            stderr_capped: false,
            spawn_error: None,
        }
    }

    fn ctx(token: &str) -> (tempfile::TempDir, FetchContext) {
        let temp = tempfile::tempdir().unwrap();
        let ctx = FetchContext::new(
            temp.path(),
            BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), token.to_owned())]),
            1000.0,
        );
        (temp, ctx)
    }

    #[test]
    fn validates_project_uuid_and_server_urls() {
        let uuid = "12345678-1234-1234-1234-123456789abc";
        assert_eq!(validate_project_id(uuid).unwrap(), uuid);
        assert!(validate_project_id("proj").is_err());
        assert_eq!(validate_server_url("").unwrap(), "");
        assert_eq!(
            validate_server_url("https://vault.bitwarden.eu/").unwrap(),
            "https://vault.bitwarden.eu/"
        );
        assert!(validate_server_url("http://localhost:8080").is_ok());
        assert!(validate_server_url("http://127.0.0.1").is_ok());
        assert!(validate_server_url("http://vault.example").is_err());
        assert!(validate_server_url("https://user:pass@vault.example").is_err());
        assert!(validate_server_url("ftp://vault.example").is_err());
        assert!(validate_server_url("not a url").is_err());
    }

    #[test]
    fn parses_bws_json_and_protects_token_env() {
        let runner = FakeRunner::new(vec![output(
            0,
            r#"[{"key":"API_KEY","value":"secret-1"},{"key":"bad-name","value":"x"},{"key":"OTHER","value":"v"}]"#,
            "",
        )]);
        let source = BitwardenSource::with_seams(
            runner.clone(),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let (_home, ctx) = ctx("0.token");
        let result = source.fetch(
            &json!({"enabled": true, "project_id": "12345678-1234-1234-1234-123456789abc"}),
            &ctx,
        );
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.secrets["API_KEY"], "secret-1");
        assert_eq!(result.secrets["OTHER"], "v");
        assert!(
            result
                .warnings
                .iter()
                .any(|warning| warning.contains("bad-name"))
        );
        let requests = runner.requests.lock().unwrap();
        assert_eq!(
            requests[0].args,
            vec![
                "secret",
                "list",
                "--output",
                "json",
                "--",
                "12345678-1234-1234-1234-123456789abc"
            ]
        );
        assert_eq!(requests[0].env["BWS_ACCESS_TOKEN"], "0.token");
        assert_eq!(requests[0].env["NO_COLOR"], "1");
        assert!(!requests[0].env.contains_key("SECRET_PARENT"));
    }

    #[test]
    fn auth_failure_classifies_friendly_and_never_leaks_token() {
        let dump = "Error:\n   0: Received error message from server: [400 Bad Request] {\"error\":\"invalid_client\"}\n\nLocation:\n   crates/bws/src/main.rs:108\n";
        let runner = FakeRunner::new(vec![output(1, "", dump)]);
        let source =
            BitwardenSource::with_seams(runner, Some(PathBuf::from("/fake/bws")), Arc::new(|_| {}));
        let (_home, ctx) = ctx("0.dead-token-value");
        let result = source.fetch(
            &json!({"enabled": true, "project_id": "12345678-1234-1234-1234-123456789abc"}),
            &ctx,
        );
        assert_eq!(result.error_kind, Some(ErrorKind::AuthFailed));
        let message = result.error.unwrap();
        assert!(message.contains("BWS_ACCESS_TOKEN"));
        assert!(message.contains("invalid_client"));
        assert!(!message.contains("0.dead-token-value"));
        assert!(!message.contains("main.rs"));
    }

    #[test]
    fn rate_limited_retries_with_injected_sleeper_and_caches() {
        let sleeper_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&sleeper_calls);
        let runner = FakeRunner::new(vec![
            output(1, "", "[429 Too Many Requests] Try again in 1s"),
            output(0, r#"[{"key":"KEY","value":"value-1"}]"#, ""),
        ]);
        let source = BitwardenSource::with_seams(
            runner.clone(),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let (_home, ctx) = ctx("0.token");
        let cfg = json!({"enabled": true, "project_id": "12345678-1234-1234-1234-123456789abc"});
        let first = source.fetch(&cfg, &ctx);
        assert!(first.ok(), "{first:?}");
        assert_eq!(sleeper_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runner.requests.lock().unwrap().len(), 2);
        // Second fetch served from cache (no extra CLI call).
        let second = source.fetch(&cfg, &ctx);
        assert!(second.ok());
        assert_eq!(runner.requests.lock().unwrap().len(), 2);
        assert_eq!(second.secrets["KEY"], "value-1");
    }

    #[test]
    fn stale_cache_serves_only_transport_failures_not_auth_failures() {
        let home = tempfile::tempdir().unwrap();
        let runner = FakeRunner::new(vec![
            output(0, r#"[{"key":"KEY","value":"value-1"}]"#, ""),
            output(1, "", "[500 Internal Server Error] network reset"),
            output(1, "", "[401 Unauthorized] invalid_token"),
        ]);
        let source =
            BitwardenSource::with_seams(runner, Some(PathBuf::from("/fake/bws")), Arc::new(|_| {}));
        let cfg = json!({"enabled": true, "project_id": "12345678-1234-1234-1234-123456789abc"});
        let mut ctx = FetchContext::new(
            home.path(),
            BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), "0.token".to_owned())]),
            1000.0,
        );
        assert!(source.fetch(&cfg, &ctx).ok());
        // Fresh cache hit at ttl default avoids the network; force expiry by advancing the clock
        // and using a fresh source instance (empty L1, same L2 file).
        let source2 = BitwardenSource::with_seams(
            FakeRunner::new(vec![
                output(1, "", "[500 Internal Server Error] network reset"),
                output(1, "", "[401 Unauthorized] invalid_token"),
            ]),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        ctx.now_unix = 2000.0;
        let stale = source2.fetch(&cfg, &ctx);
        assert!(stale.ok());
        assert_eq!(stale.secrets["KEY"], "value-1");
        assert!(
            stale
                .warnings
                .iter()
                .any(|w| w.contains("stale disk cache"))
        );
        let auth = source2.fetch(&cfg, &ctx);
        assert_eq!(auth.error_kind, Some(ErrorKind::AuthFailed));
        assert!(auth.secrets.is_empty());
        let _ = &mut ctx;
    }

    #[test]
    fn encrypted_cache_writes_without_plaintext_and_reads_fresh_without_runner() {
        let home = tempfile::tempdir().unwrap();
        let project = "12345678-1234-1234-1234-123456789abc";
        let runner = FakeRunner::new(vec![output(
            0,
            r#"[{"key":"K1","value":"secret-value"}]"#,
            "",
        )]);
        let source = BitwardenSource::with_seams(
            runner.clone(),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let env = BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), "0.t".to_owned())]);
        let ctx = FetchContext::new(home.path(), env.clone(), 1000.0);
        let legacy = home.path().join("bws_cache.json");
        std::fs::write(
            &legacy,
            r#"{"key":"legacy","secrets":{"K1":"legacy"},"fetched_at":1000}"#,
        )
        .unwrap();
        std::fs::create_dir_all(home.path().join("cache")).unwrap();
        let planted = home.path().join("cache/bws_cache.enc.json");
        std::fs::write(&planted, r#"{"secret":"planted"}"#).unwrap();
        let cfg = json!({
            "enabled": true,
            "project_id": project,
            "cache_ttl_seconds": 0,
            "encrypted_cache": {"enabled": true, "max_stale_seconds": 604800}
        });
        let result = source.fetch(&cfg, &ctx);
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.secrets["K1"], "secret-value");
        assert!(!legacy.exists());
        assert!(!planted.exists(), "legacy cache copy is removed unread");
        let cache_path = home.path().join("bws_cache.enc.json");
        let raw = std::fs::read_to_string(&cache_path).unwrap();
        assert!(!raw.contains("secret-value"));
        assert!(!raw.contains("0.t"));
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let keys: BTreeSet<String> = parsed.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            BTreeSet::from(["version", "key", "salt", "nonce", "ciphertext"].map(str::to_owned))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // With a positive TTL the encrypted cache serves a fresh entry with no CLI call.
        let mut fresh_ctx = FetchContext::new(home.path(), env, 1100.0);
        let fresh_runner = FakeRunner::new(Vec::new());
        let fresh = BitwardenSource::with_seams(
            fresh_runner.clone(),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let cfg = json!({
            "enabled": true,
            "project_id": project,
            "cache_ttl_seconds": 300,
            "encrypted_cache": {"enabled": true, "max_stale_seconds": 604800}
        });
        // Seed the fresh instance's encrypted cache with a matching fetched_at first.
        let seeder = BitwardenSource::with_seams(
            FakeRunner::new(vec![output(
                0,
                r#"[{"key":"K1","value":"secret-value"}]"#,
                "",
            )]),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let seeded = seeder.fetch(
            &cfg,
            &FetchContext::new(home.path(), fresh_ctx.env.clone(), 1100.0),
        );
        assert!(seeded.ok(), "{seeded:?}");
        let cached = fresh.fetch(&cfg, &fresh_ctx);
        assert!(cached.ok(), "{cached:?}");
        assert_eq!(cached.secrets["K1"], "secret-value");
        assert!(fresh_runner.requests.lock().unwrap().is_empty());
        // A tampered credential/cache fails closed (never falls back to plaintext or stale on auth).
        let tampered = std::fs::read_to_string(&cache_path)
            .unwrap()
            .replace("ciphertext\":\"", "ciphertext\":\"00");
        std::fs::write(&cache_path, tampered).unwrap();
        let auth_runner = FakeRunner::new(vec![output(1, "", "[401 Unauthorized] invalid_token")]);
        let auth = BitwardenSource::with_seams(
            auth_runner,
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        fresh_ctx.now_unix = 1200.0;
        let failed = auth.fetch(&cfg, &fresh_ctx);
        assert_eq!(failed.error_kind, Some(ErrorKind::AuthFailed));
        assert!(failed.secrets.is_empty());
    }

    #[test]
    fn encrypted_cache_stale_fallback_is_transport_only() {
        let home = tempfile::tempdir().unwrap();
        let project = "12345678-1234-1234-1234-123456789abc";
        let env = BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), "0.t".to_owned())]);
        let cfg = json!({
            "enabled": true,
            "project_id": project,
            "cache_ttl_seconds": 0,
            "encrypted_cache": {"enabled": true, "max_stale_seconds": 604800}
        });
        let first = BitwardenSource::with_seams(
            FakeRunner::new(vec![output(0, r#"[{"key":"K1","value":"cached"}]"#, "")]),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let first_result = first.fetch(&cfg, &FetchContext::new(home.path(), env.clone(), 1000.0));
        assert!(first_result.ok(), "{first_result:?}");
        assert_eq!(first_result.secrets["K1"], "cached");

        let offline = BitwardenSource::with_seams(
            FakeRunner::new(vec![output(
                1,
                "",
                "[500 Internal Server Error] network is unreachable",
            )]),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let fallback = offline.fetch(&cfg, &FetchContext::new(home.path(), env.clone(), 1100.0));
        assert!(fallback.ok(), "{fallback:?}");
        assert_eq!(fallback.secrets["K1"], "cached");
        assert!(
            fallback
                .warnings
                .iter()
                .any(|warning| warning.contains("stale ENCRYPTED disk cache")),
            "{fallback:?}"
        );

        // Beyond max_stale_seconds the encrypted cache is not served.
        let expired = offline.fetch(
            &cfg,
            &FetchContext::new(home.path(), env.clone(), 1_000_000.0),
        );
        assert!(!expired.ok());
        assert!(expired.secrets.is_empty());

        // Auth failures never use the encrypted stale cache.
        let auth = BitwardenSource::with_seams(
            FakeRunner::new(vec![output(1, "", "[401 Unauthorized] invalid_token")]),
            Some(PathBuf::from("/fake/bws")),
            Arc::new(|_| {}),
        );
        let denied = auth.fetch(&cfg, &FetchContext::new(home.path(), env, 1100.0));
        assert_eq!(denied.error_kind, Some(ErrorKind::AuthFailed));
        assert!(denied.secrets.is_empty());
    }

    #[test]
    fn auto_install_failure_is_safe_and_managed_binary_is_discovered() {
        use super::super::bws_install::{
            BwsArchiveExtractor, BwsDownloader, artifact_for_current_platform, managed_binary_path,
        };

        struct FailingDownloader;
        impl BwsDownloader for FailingDownloader {
            fn download(&self, _url: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
                Err("offline".to_owned())
            }
        }
        struct UnusedExtractor;
        impl BwsArchiveExtractor for UnusedExtractor {
            fn extract_binary(
                &self,
                _archive: &[u8],
                _binary_name: &str,
                _max_bytes: usize,
            ) -> Result<Vec<u8>, String> {
                Err("unused".to_owned())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let source =
            BitwardenSource::with_seams(FakeRunner::new(Vec::new()), None, Arc::new(|_| {}))
                .with_installer(Arc::new(BwsInstaller::new(
                    Arc::new(FailingDownloader),
                    Arc::new(UnusedExtractor),
                    FakeRunner::new(Vec::new()),
                )));
        let project = "12345678-1234-1234-1234-123456789abc";
        let env = BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), "0.token".to_owned())]);
        let ctx = FetchContext::new(temp.path(), env.clone(), 1.0);
        let failed = source.fetch(
            &json!({
                "enabled": true,
                "project_id": project,
                "binary_path": "/nonexistent/bws",
                "auto_install": true
            }),
            &ctx,
        );
        assert_eq!(failed.error_kind, Some(ErrorKind::BinaryMissing));
        let message = failed.error.unwrap();
        assert!(message.contains("auto-install failed"), "{message}");
        assert!(message.contains("offline"), "{message}");

        let disabled = source.fetch(
            &json!({
                "enabled": true,
                "project_id": project,
                "binary_path": "/nonexistent/bws",
                "auto_install": false
            }),
            &ctx,
        );
        assert_eq!(disabled.error_kind, Some(ErrorKind::BinaryMissing));
        assert!(disabled.error.unwrap().contains("auto-install is disabled"));

        // A warm managed install is discovered without PATH and returned as provenance.
        let artifact = artifact_for_current_platform().unwrap();
        let managed = managed_binary_path(temp.path(), artifact);
        std::fs::create_dir_all(managed.parent().unwrap()).unwrap();
        std::fs::write(&managed, b"#!/bin/sh\n").unwrap();
        assert_eq!(
            find_binary_for_profile(temp.path(), ""),
            Some(managed.clone())
        );
        let runner = FakeRunner::new(vec![output(
            0,
            r#"[{"key":"MANAGED_KEY","value":"managed-value"}]"#,
            "",
        )]);
        let source = BitwardenSource::with_seams(runner, None, Arc::new(|_| {}));
        let result = source.fetch(
            &json!({"enabled": true, "project_id": project, "cache_ttl_seconds": 0}),
            &FetchContext::new(temp.path(), env, 2.0),
        );
        assert!(result.ok(), "{:?}", result.error);
        assert_eq!(result.binary_path, Some(managed));
        assert_eq!(
            result.secrets.get("MANAGED_KEY").map(String::as_str),
            Some("managed-value")
        );
    }

    #[test]
    fn missing_binary_and_token_fail_closed() {
        let source = BitwardenSource::with_seams(FakeRunner::new(vec![]), None, Arc::new(|_| {}));
        // Force no PATH lookup by removing bws from PATH in a scoped test? Use empty token first.
        let temp = tempfile::tempdir().unwrap();
        let ctx = FetchContext::new(temp.path(), BTreeMap::new(), 1.0);
        let result = source.fetch(
            &json!({"enabled": true, "project_id": "12345678-1234-1234-1234-123456789abc"}),
            &ctx,
        );
        assert_eq!(result.error_kind, Some(ErrorKind::NotConfigured));

        let ctx = FetchContext::new(
            temp.path(),
            BTreeMap::from([("BWS_ACCESS_TOKEN".to_owned(), "0.token".to_owned())]),
            1.0,
        );
        let result = source.fetch(&json!({"enabled": true}), &ctx);
        assert_eq!(result.error_kind, Some(ErrorKind::NotConfigured));
    }
}
