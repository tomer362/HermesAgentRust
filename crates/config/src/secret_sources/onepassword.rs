//! 1Password (`op` CLI) secret source (upstream `agent/secret_sources/onepassword.py`).
//!
//! Users map env-var names to `op://vault/item/field` references under `secrets.onepassword.env`;
//! each reference is resolved with one `op read -- <ref>` call using whatever auth the user's `op`
//! already has (service-account token headless, `OP_SESSION_*` interactive). Hermes never
//! authenticates on the user's behalf and failures never block startup. Complete pulls are cached
//! in-process and under `<profile>/op_cache.json` (`0600`, values only; auth material is hashed
//! into the cache key, never stored). The runner, binary and clock are injectable seams.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::cache::{CachedFetch, SecretCache, fingerprint};
use super::command::{
    CommandRequest, CommandRunner, SystemCommandRunner, build_minimal_provider_env, scrub_ansi,
};
use super::{ErrorKind, FetchContext, FetchResult, SecretSource, SourceShape, is_valid_env_name};

const OP_RUN_TIMEOUT_SECS: f64 = 30.0;
const DEFAULT_TOKEN_ENV: &str = "OP_SERVICE_ACCOUNT_TOKEN";
const OP_ENV_ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "SystemRoot",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_CONFIG_HOME",
    "XDG_RUNTIME_DIR",
    "OP_CONFIG_DIR",
    "OP_ACCOUNT",
    "OP_CONNECT_HOST",
    "OP_CONNECT_TOKEN",
    "OP_LOAD_DESKTOP_APP_SETTINGS",
];

fn classify_op_error(message: &str) -> ErrorKind {
    let lowered = message.to_ascii_lowercase();
    for (kind, needles) in [
        (ErrorKind::Timeout, &["timed out"][..]),
        (
            ErrorKind::BinaryMissing,
            &["not found on path", "not an executable", "failed to invoke"][..],
        ),
        (
            ErrorKind::AuthFailed,
            &[
                "unauthorized",
                "not signed in",
                "session expired",
                "authentication",
                "401",
                "403",
            ][..],
        ),
        (ErrorKind::EmptyValue, &["empty value"][..]),
        (
            ErrorKind::Network,
            &["network", "connection", "resolve host", "dns"][..],
        ),
    ] {
        if needles.iter().any(|needle| lowered.contains(needle)) {
            return kind;
        }
    }
    ErrorKind::Internal
}

/// Validate `name -> op://...` bindings, returning `(valid, warnings)`.
pub fn validate_references(references: Option<&Value>) -> (BTreeMap<String, String>, Vec<String>) {
    let mut valid = BTreeMap::new();
    let mut warnings = Vec::new();
    let Some(map) = references.and_then(Value::as_object) else {
        return (valid, warnings);
    };
    for (name, reference) in map {
        if !is_valid_env_name(name) {
            warnings.push(format!("Skipping {name:?}: not a valid env-var name"));
            continue;
        }
        let Some(text) = reference.as_str() else {
            warnings.push(format!("Skipping {name:?}: reference is not a string"));
            continue;
        };
        let trimmed = text.trim();
        if !trimmed.starts_with("op://") {
            warnings.push(format!(
                "Skipping {name:?}: {trimmed:?} is not an op:// secret reference"
            ));
            continue;
        }
        valid.insert(name.clone(), trimmed.to_owned());
    }
    (valid, warnings)
}

fn auth_fingerprint(ctx: &FetchContext, token_env: &str) -> String {
    let mut parts = Vec::new();
    for (label, var) in [
        ("token", token_env),
        ("account", "OP_ACCOUNT"),
        ("connect_host", "OP_CONNECT_HOST"),
        ("connect_token", "OP_CONNECT_TOKEN"),
    ] {
        parts.push(format!("{label}={}", ctx.get(var).unwrap_or("")));
    }
    let session_keys: Vec<&String> = ctx
        .env
        .keys()
        .filter(|key| key.starts_with("OP_SESSION_"))
        .collect();
    for key in session_keys {
        parts.push(format!(
            "{key}={}",
            ctx.env.get(key).map(String::as_str).unwrap_or("")
        ));
    }
    fingerprint(&parts.join("\n"))
}

fn refs_fingerprint(references: &BTreeMap<String, String>) -> String {
    let material = references
        .iter()
        .map(|(name, reference)| format!("{name}={reference}"))
        .collect::<Vec<_>>()
        .join("\n");
    fingerprint(&material)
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

fn find_op(binary_path: &str) -> Option<PathBuf> {
    let pinned = binary_path.trim();
    if !pinned.is_empty() {
        let candidate = PathBuf::from(pinned);
        return candidate.is_file().then_some(candidate);
    }
    find_on_path("op")
}

fn op_child_env(ctx: &FetchContext, token_value: &str) -> BTreeMap<String, String> {
    let mut extra = BTreeMap::new();
    for (key, value) in &ctx.env {
        if key.starts_with("OP_SESSION_") {
            extra.insert(key.clone(), value.clone());
        }
    }
    if !token_value.is_empty() {
        extra.insert(
            "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
            token_value.to_owned(),
        );
    }
    build_minimal_provider_env(&ctx.env, OP_ENV_ALLOW, &extra)
}

fn scrub(text: &str) -> String {
    scrub_ansi(text).replace('\u{1b}', "").trim().to_owned()
}

fn missing_binary_error(binary_path: &str) -> String {
    if binary_path.trim().is_empty() {
        "secrets.onepassword.enabled is true but the op CLI was not found on PATH.  Install it (https://developer.1password.com/docs/cli/get-started/) or set secrets.onepassword.binary_path.".to_owned()
    } else {
        format!(
            "secrets.onepassword.binary_path ({:?}) is not an executable op binary.",
            binary_path.trim()
        )
    }
}

/// Resolve the 1Password CLI: explicit configured path or PATH lookup.
pub fn find_binary(binary_path: &str) -> Option<PathBuf> {
    find_op(binary_path)
}

/// Probe `op whoami` through the injectable runner; returns a short identity string or safe error.
pub fn probe_whoami(
    runner: Arc<dyn CommandRunner>,
    binary: &Path,
    account: &str,
    token: &str,
    source_env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut extra = BTreeMap::new();
    let token = token.trim();
    if !token.is_empty() {
        extra.insert("OP_SERVICE_ACCOUNT_TOKEN".to_owned(), token.to_owned());
    }
    let mut env = build_minimal_provider_env(source_env, OP_ENV_ALLOW, &extra);
    if !token.is_empty() {
        // A candidate token probe must not be vouched for by Connect credentials.
        env.remove("OP_CONNECT_HOST");
        env.remove("OP_CONNECT_TOKEN");
    }
    let mut args = vec!["whoami".to_owned()];
    if !account.trim().is_empty() {
        args.push("--account".to_owned());
        args.push(account.trim().to_owned());
    }
    let output = runner.run(&CommandRequest {
        program: binary.display().to_string(),
        args,
        env,
        timeout: Duration::from_secs(10),
        max_output_bytes: 256 * 1024,
        label: "op".to_owned(),
        stdin: None,
    });
    if output.timed_out {
        return Err("op whoami timed out after 10s".to_owned());
    }
    if output.spawn_error.is_some() {
        return Err("op binary is not available".to_owned());
    }
    if output.status != 0 {
        let detail: String = scrub(&output.stderr_lossy())
            .replace('\n', " ")
            .chars()
            .take(200)
            .collect();
        return Err(if detail.is_empty() {
            format!("op whoami exited {}", output.status)
        } else {
            format!("op did not accept the token: {detail}")
        });
    }
    let identity = output
        .stdout_lossy()
        .trim()
        .replace('\n', " ")
        .chars()
        .take(120)
        .collect::<String>();
    Ok(if identity.is_empty() {
        "authenticated".to_owned()
    } else {
        identity
    })
}

/// Injectable seams for deterministic tests.
pub struct OnePasswordSource {
    runner: Arc<dyn CommandRunner>,
    binary: Option<PathBuf>,
    cache: Mutex<SecretCache>,
}

impl Default for OnePasswordSource {
    fn default() -> Self {
        Self::with_runner(Arc::new(SystemCommandRunner))
    }
}

impl std::fmt::Debug for OnePasswordSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OnePasswordSource")
            .field("binary", &self.binary)
            .finish()
    }
}

impl OnePasswordSource {
    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            binary: None,
            cache: Mutex::new(SecretCache::new("op_cache.json")),
        }
    }

    pub fn with_seams(runner: Arc<dyn CommandRunner>, binary: Option<PathBuf>) -> Self {
        Self {
            runner,
            binary,
            cache: Mutex::new(SecretCache::new("op_cache.json")),
        }
    }

    pub fn clear_caches(&self, home_path: &Path) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear(home_path);
    }

    fn resolve_binary(&self, cfg: &Value) -> Option<PathBuf> {
        if let Some(binary) = &self.binary {
            return Some(binary.clone());
        }
        let binary_path = cfg
            .as_object()
            .and_then(|map| map.get("binary_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        find_op(binary_path)
    }

    fn read_reference(
        &self,
        op: &Path,
        reference: &str,
        account: &str,
        token_value: &str,
        ctx: &FetchContext,
    ) -> Result<String, String> {
        let mut args = vec!["read".to_owned()];
        if !account.is_empty() {
            args.push("--account".to_owned());
            args.push(account.to_owned());
        }
        args.push("--".to_owned());
        args.push(reference.to_owned());
        let output = self.runner.run(&CommandRequest {
            program: op.display().to_string(),
            args,
            env: op_child_env(ctx, token_value),
            timeout: Duration::from_secs_f64(OP_RUN_TIMEOUT_SECS),
            max_output_bytes: 4 * 1024 * 1024,
            label: "op".to_owned(),
            stdin: None,
        });
        if output.timed_out {
            return Err(format!(
                "op read timed out after {OP_RUN_TIMEOUT_SECS}s for {reference:?}"
            ));
        }
        if let Some(error) = output.spawn_error {
            return Err(format!("failed to invoke op for {reference:?}: {error}"));
        }
        if output.status != 0 {
            let err: String = scrub(&output.stderr_lossy()).chars().take(200).collect();
            if !err.is_empty() {
                return Err(format!("op read failed for {reference:?}: {err}"));
            }
            return Err(format!(
                "op read exited {} for {reference:?}",
                output.status
            ));
        }
        let value = output
            .stdout_lossy()
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if value.trim().is_empty() {
            return Err(format!("op read returned an empty value for {reference:?}"));
        }
        Ok(value)
    }

    fn fetch_inner(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult {
        let mut result = FetchResult::default();
        let (valid, warnings) = validate_references(cfg.as_object().and_then(|map| map.get("env")));
        result.warnings.extend(warnings);
        if valid.is_empty() {
            if result.warnings.is_empty() {
                result.fail(
                    "secrets.onepassword.enabled is true but the env: map is empty.  Add ENV_VAR: op://vault/item/field entries.",
                    ErrorKind::NotConfigured,
                );
            }
            return result;
        }
        let binary_path = cfg
            .as_object()
            .and_then(|map| map.get("binary_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(op) = self.resolve_binary(cfg) else {
            return result.fail(missing_binary_error(binary_path), ErrorKind::BinaryMissing);
        };
        result.binary_path = Some(op.clone());
        let account = cfg
            .as_object()
            .and_then(|map| map.get("account"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let token_env = self.token_env(cfg);
        let token_value = ctx.get(&token_env).unwrap_or("").trim().to_owned();
        let ttl = cfg
            .as_object()
            .and_then(|map| map.get("cache_ttl_seconds"))
            .and_then(|value| value.as_f64())
            .unwrap_or(300.0);
        let cache_key = format!(
            "{}|{}|{}",
            auth_fingerprint(ctx, &token_env),
            account,
            refs_fingerprint(&valid)
        );
        if ttl > 0.0
            && let Some(cached) = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .lookup(&cache_key, ttl, ctx.now_unix, &ctx.home_path)
        {
            result.secrets = cached.secrets;
            return result;
        }
        let mut secrets = BTreeMap::new();
        let mut read_errors = 0usize;
        for (name, reference) in &valid {
            match self.read_reference(&op, reference, &account, &token_value, ctx) {
                Ok(value) => {
                    secrets.insert(name.clone(), value);
                }
                Err(error) => {
                    let _kind = classify_op_error(&error);
                    result.warnings.push(error);
                    read_errors += 1;
                }
            }
        }
        if read_errors == 0 && !secrets.is_empty() {
            let entry = CachedFetch {
                secrets: secrets.clone(),
                fetched_at: ctx.now_unix,
            };
            self.cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .store(&cache_key, entry, ttl, &ctx.home_path, true);
        }
        result.secrets = secrets;
        result
    }
}

impl SecretSource for OnePasswordSource {
    fn name(&self) -> &str {
        "onepassword"
    }

    fn label(&self) -> String {
        "1Password".to_owned()
    }

    fn shape(&self) -> SourceShape {
        SourceShape::Mapped
    }

    fn scheme(&self) -> Option<&str> {
        Some("op")
    }

    fn token_env_key(&self) -> Option<&str> {
        Some("service_account_token_env")
    }

    fn default_token_env(&self) -> &str {
        DEFAULT_TOKEN_ENV
    }

    fn override_existing_default(&self) -> bool {
        true
    }

    fn fetch(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult {
        self.fetch_inner(cfg, ctx)
    }

    fn remediation(&self, kind: Option<ErrorKind>, cfg: &Value) -> String {
        let token_env = self.token_env(cfg);
        match kind {
            Some(ErrorKind::AuthFailed) | Some(ErrorKind::AuthExpired) => format!(
                "Run `hermes secrets onepassword token` to paste a fresh service-account token ({token_env}), or `op signin` for an interactive session."
            ),
            Some(ErrorKind::BinaryMissing) => {
                "Install the 1Password CLI (https://developer.1password.com/docs/cli/get-started/) or set secrets.onepassword.binary_path.".to_owned()
            }
            _ => super::SecretSource::remediation_default(self, kind, cfg),
        }
    }

    fn diagnose(&self, cfg: &Value, ctx: &FetchContext) -> Vec<String> {
        if !self.is_enabled(cfg) {
            return Vec::new();
        }
        let mut messages = Vec::new();
        let (valid, warnings) = validate_references(cfg.as_object().and_then(|map| map.get("env")));
        messages.extend(warnings);
        if valid.is_empty() && messages.is_empty() {
            messages.push("secrets.onepassword.env is empty".to_owned());
        }
        let binary_path = cfg
            .as_object()
            .and_then(|map| map.get("binary_path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if self.resolve_binary(cfg).is_none() {
            messages.push(missing_binary_error(binary_path));
        }
        let token_env = self.token_env(cfg);
        if ctx
            .get(&token_env)
            .is_none_or(|value| value.trim().is_empty())
        {
            messages.push(format!(
                "{token_env} is not set (an interactive `op` session may still work)"
            ));
        }
        messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_sources::command::CommandOutput;
    use serde_json::json;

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
                    stderr: b"not signed in".to_vec(),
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

    #[test]
    fn validates_references_and_skips_bad_bindings_with_warnings() {
        let refs = json!({
            "OPENAI_API_KEY": " op://Private/OpenAI/api key ",
            "bad-name": "op://V/I/F",
            "NOT_OP": "https://example.test",
            "NUM": 42
        });
        let (valid, warnings) = validate_references(Some(&refs));
        assert_eq!(valid.len(), 1);
        assert_eq!(valid["OPENAI_API_KEY"], "op://Private/OpenAI/api key");
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn reads_references_with_injected_runner_and_hides_token() {
        let runner = FakeRunner::new(vec![
            output(0, "secret-one\n", ""),
            output(0, "secret-two  \n", ""),
        ]);
        let source = OnePasswordSource::with_seams(runner.clone(), Some(PathBuf::from("/fake/op")));
        let temp = tempfile::tempdir().unwrap();
        let ctx = FetchContext::new(
            temp.path(),
            BTreeMap::from([
                (
                    "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
                    "ops-token-secret".to_owned(),
                ),
                ("OP_SESSION_work".to_owned(), "session-value".to_owned()),
                ("UNRELATED_SECRET".to_owned(), "nope".to_owned()),
            ]),
            100.0,
        );
        let result = source.fetch(
            &json!({
                "enabled": true,
                "env": {
                    "A_KEY": "op://Vault/Item/field",
                    "B_KEY": "op://Vault/Item/other"
                }
            }),
            &ctx,
        );
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.secrets["A_KEY"], "secret-one");
        assert_eq!(result.secrets["B_KEY"], "secret-two  ");
        let requests = runner.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].args,
            vec!["read", "--", "op://Vault/Item/field"]
        );
        assert_eq!(
            requests[0].env["OP_SERVICE_ACCOUNT_TOKEN"],
            "ops-token-secret"
        );
        assert_eq!(requests[0].env["OP_SESSION_work"], "session-value");
        assert!(!requests[0].env.contains_key("UNRELATED_SECRET"));
        assert_eq!(requests[0].env["NO_COLOR"], "1");
    }

    #[test]
    fn per_ref_failure_warns_and_is_not_cached_but_complete_pull_is() {
        let runner = FakeRunner::new(vec![
            output(0, "secret-one\n", ""),
            output(1, "", "not signed in"),
            output(0, "secret-one\n", ""),
            output(0, "secret-two\n", ""),
        ]);
        let source = OnePasswordSource::with_seams(runner.clone(), Some(PathBuf::from("/fake/op")));
        let temp = tempfile::tempdir().unwrap();
        let ctx = FetchContext::new(PathBuf::from(temp.path()), BTreeMap::new(), 100.0);
        let cfg = json!({
            "enabled": true,
            "env": {"A_KEY": "op://V/I/A", "B_KEY": "op://V/I/B"}
        });
        let partial = source.fetch(&cfg, &ctx);
        assert!(partial.ok());
        assert_eq!(partial.secrets.len(), 1);
        assert_eq!(partial.warnings.len(), 1);
        assert!(partial.warnings[0].contains("op read failed"));
        // Incomplete pull not cached: next fetch retries both.
        let complete = source.fetch(&cfg, &ctx);
        assert_eq!(complete.secrets.len(), 2);
        assert_eq!(runner.requests.lock().unwrap().len(), 4);
        // Complete pull is cached: no additional calls.
        let cached = source.fetch(&cfg, &ctx);
        assert_eq!(cached.secrets.len(), 2);
        assert_eq!(runner.requests.lock().unwrap().len(), 4);
    }

    #[test]
    fn missing_binary_and_empty_map_fail_closed() {
        let source = OnePasswordSource::with_seams(FakeRunner::new(vec![]), None);
        let temp = tempfile::tempdir().unwrap();
        let ctx = FetchContext::new(temp.path(), BTreeMap::new(), 1.0);
        let empty = source.fetch(&json!({"enabled": true}), &ctx);
        assert_eq!(empty.error_kind, Some(ErrorKind::NotConfigured));

        let cfg = json!({"enabled": true, "binary_path": "/definitely/missing/op", "env": {"K": "op://V/I/F"}});
        let missing = source.fetch(&cfg, &ctx);
        assert_eq!(missing.error_kind, Some(ErrorKind::BinaryMissing));
        assert!(missing.error.unwrap().contains("binary_path"));
    }
}
