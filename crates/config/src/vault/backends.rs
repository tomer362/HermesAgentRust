//! External password-manager login backends for the browser/RPC vault (upstream
//! `agent/vault_backends/{onepassword,bitwarden,unlock,base}.py`).
//!
//! The local encrypted vault is always enabled. 1Password (`op`) and Bitwarden Password Manager
//! (`bw`) are detected from their CLI and used unless `vault.<name>.enabled: false` turns them
//! off. They stay locked until unlocked with the master password through a non-interactive CLI
//! channel (`op signin --raw` stdin, `bw unlock --raw --passwordenv` child env). Session tokens
//! live in process memory only, keyed per profile + backend, with an idle TTL and a lock
//! generation fence so an unlock racing a lock cannot resurrect a token. All CLI execution goes
//! through the injectable [`CommandRunner`] seam; tests never touch a real manager or network.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::credentials::ProfileEnv;
use crate::document;
use crate::profile_config;
use crate::secret_sources::command::{
    CommandOutput, CommandRequest, CommandRunner, SystemCommandRunner, build_minimal_provider_env,
    scrub_ansi,
};

use super::items::{VaultItemMeta, normalize_origin, totp_now};
use super::{VaultStore, register_secret_value, register_secret_value_for};

const CLI_TIMEOUT_SECS: f64 = 30.0;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const IDLE_TTL_SECS: f64 = 30.0 * 60.0;
const BW_BINARY: &str = "bw";
const OP_BINARY: &str = "op";
const BW_MASTER_ENV: &str = "HERMES_BW_MASTER";

const OP_ENV_ALLOW: &[&str] = &[
    "OP_CONFIG_DIR",
    "OP_ACCOUNT",
    "OP_CONNECT_HOST",
    "OP_CONNECT_TOKEN",
    "OP_LOAD_DESKTOP_APP_SETTINGS",
];
const BW_ENV_ALLOW: &[&str] = &[
    "XDG_CONFIG_HOME",
    "BITWARDENCLI_APPDATA_DIR",
    "APPDATA",
    "LOCALAPPDATA",
];

/// Supported login sources in upstream `enabled_backends` order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VaultLoginSource {
    Local,
    OnePassword,
    Bitwarden,
}

impl VaultLoginSource {
    pub const ALL: [VaultLoginSource; 3] = [
        VaultLoginSource::Local,
        VaultLoginSource::OnePassword,
        VaultLoginSource::Bitwarden,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::OnePassword => "onepassword",
            Self::Bitwarden => "bitwarden",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Local => "Hermes vault",
            Self::OnePassword => "1Password",
            Self::Bitwarden => "Bitwarden",
        }
    }

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Local => "vault_",
            Self::OnePassword => "op:",
            Self::Bitwarden => "bw:",
        }
    }

    pub fn needs_unlock(self) -> bool {
        !matches!(self, Self::Local)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "local" => Some(Self::Local),
            "onepassword" => Some(Self::OnePassword),
            "bitwarden" => Some(Self::Bitwarden),
            _ => None,
        }
    }

    pub fn from_handle(handle: &str) -> Self {
        if handle.starts_with(Self::OnePassword.prefix()) {
            Self::OnePassword
        } else if handle.starts_with(Self::Bitwarden.prefix()) {
            Self::Bitwarden
        } else {
            Self::Local
        }
    }
}

/// Status row for `vault.sources` / `hermes vault sources`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultSourceStatus {
    pub name: String,
    pub display_name: String,
    pub enabled: bool,
    pub needs_unlock: bool,
    pub unlocked: bool,
    pub installed: bool,
}

impl VaultSourceStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "display_name": self.display_name,
            "enabled": self.enabled,
            "needs_unlock": self.needs_unlock,
            "unlocked": self.unlocked,
            "installed": self.installed,
        })
    }
}

/// One listed vault item with the backend that supplied it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedVaultItem {
    pub backend: String,
    pub meta: VaultItemMeta,
}

impl ListedVaultItem {
    pub fn to_json(&self) -> Value {
        let mut value = self.meta.to_json();
        if let Some(object) = value.as_object_mut() {
            object.insert("backend".to_owned(), Value::String(self.backend.clone()));
        }
        value
    }
}

/// Safe failure taxonomy for metadata/secret lookup across backends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaultResolveError {
    NotFound,
    Locked { source: VaultLoginSource },
    Failed(String),
}

impl std::fmt::Display for VaultResolveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("no vault item with this handle"),
            Self::Locked { source } => {
                write!(formatter, "{} is locked", source.display_name())
            }
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for VaultResolveError {}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SessionKey {
    root: String,
    backend: String,
}

#[derive(Clone)]
struct SessionToken {
    value: String,
    last_used: f64,
}

#[derive(Default)]
struct SessionState {
    tokens: BTreeMap<SessionKey, SessionToken>,
    owners: BTreeMap<SessionKey, Option<String>>,
    generations: BTreeMap<SessionKey, u64>,
}

impl SessionState {
    fn forget(&mut self, key: &SessionKey) {
        self.tokens.remove(key);
        self.owners.remove(key);
        let generation = self.generations.entry(key.clone()).or_insert(0);
        *generation = generation.saturating_add(1);
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn canonical_root(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn lock_state<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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

fn bounded_scrub(text: &str, secret: Option<&str>) -> String {
    let raw = scrub_ansi(text).replace('\u{1b}', "");
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("Location:") && !trimmed.starts_with("Backtrace")
        })
        .collect();
    let cleaned = kept.join("\n");
    let mut cleaned = cleaned.trim().to_owned();
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        cleaned = cleaned.replace(secret, "[REDACTED]");
    }
    cleaned.chars().take(200).collect()
}

fn read_config_value(root: &Path) -> Value {
    let raw = profile_config::read_config(root).unwrap_or_default();
    document::parse_document(&raw).unwrap_or_else(|_| json!({}))
}

fn source_config(root: &Path, source: VaultLoginSource) -> Value {
    read_config_value(root)
        .get("vault")
        .and_then(Value::as_object)
        .and_then(|vault| vault.get(source.name()))
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn source_binary(root: &Path, source: VaultLoginSource) -> Option<PathBuf> {
    let cfg = source_config(root, source);
    let explicit = cfg
        .get("binary_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !explicit.is_empty() {
        let path = PathBuf::from(explicit);
        return path.is_file().then_some(path);
    }
    match source {
        VaultLoginSource::OnePassword => find_on_path(OP_BINARY),
        VaultLoginSource::Bitwarden => find_on_path(BW_BINARY),
        VaultLoginSource::Local => None,
    }
}

fn profile_secret(root: &Path, name: &str) -> Option<String> {
    if name.trim().is_empty() {
        return None;
    }
    ProfileEnv::load_profile_only(root)
        .resolve(name, |var| std::env::var(var).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn process_env() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn profile_secret_with_process(root: &Path, name: &str) -> Option<String> {
    if let Some(value) = profile_secret(root, name) {
        return Some(value);
    }
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Runtime holding the injectable command runner and in-memory manager session tokens.
pub struct VaultRuntime {
    runner: Arc<dyn CommandRunner>,
    sessions: Mutex<SessionState>,
}

impl std::fmt::Debug for VaultRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("VaultRuntime").finish()
    }
}

impl Default for VaultRuntime {
    fn default() -> Self {
        Self {
            runner: Arc::new(SystemCommandRunner),
            sessions: Mutex::new(SessionState::default()),
        }
    }
}

impl VaultRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_runner(runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            runner,
            sessions: Mutex::new(SessionState::default()),
        }
    }

    fn key_for(root: &Path, source: VaultLoginSource) -> SessionKey {
        SessionKey {
            root: canonical_root(root),
            backend: source.name().to_owned(),
        }
    }

    fn live_token(&self, root: &Path, source: VaultLoginSource, touch: bool) -> Option<String> {
        let key = Self::key_for(root, source);
        let mut state = lock_state(&self.sessions);
        let now = now_secs();
        if let Some(token) = state.tokens.get(&key).cloned() {
            if now - token.last_used > IDLE_TTL_SECS {
                state.tokens.remove(&key);
                return None;
            }
            if touch && let Some(entry) = state.tokens.get_mut(&key) {
                entry.last_used = now;
            }
            return Some(token.value);
        }
        None
    }

    fn begin_unlock(&self, root: &Path, source: VaultLoginSource) -> u64 {
        let key = Self::key_for(root, source);
        *lock_state(&self.sessions)
            .generations
            .get(&key)
            .unwrap_or(&0)
    }

    fn commit_token(
        &self,
        root: &Path,
        source: VaultLoginSource,
        token: String,
        generation: u64,
    ) -> bool {
        let key = Self::key_for(root, source);
        let mut state = lock_state(&self.sessions);
        if state.generations.get(&key).copied().unwrap_or(0) != generation {
            return false;
        }
        state.tokens.insert(
            key.clone(),
            SessionToken {
                value: token,
                last_used: now_secs(),
            },
        );
        state.owners.insert(key, None);
        true
    }

    fn service_account_token(&self, root: &Path) -> String {
        let cfg = source_config(root, VaultLoginSource::OnePassword);
        let env_name = cfg
            .get("service_account_token_env")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("OP_SERVICE_ACCOUNT_TOKEN");
        profile_secret_with_process(root, env_name).unwrap_or_default()
    }

    fn source_installed(&self, root: &Path, source: VaultLoginSource) -> bool {
        match source {
            VaultLoginSource::Local => true,
            VaultLoginSource::OnePassword | VaultLoginSource::Bitwarden => {
                source_binary(root, source).is_some()
            }
        }
    }

    fn source_enabled(&self, root: &Path, source: VaultLoginSource) -> bool {
        match source {
            VaultLoginSource::Local => true,
            VaultLoginSource::OnePassword | VaultLoginSource::Bitwarden => {
                let cfg = source_config(root, source);
                let opted_out = cfg.get("enabled").and_then(Value::as_bool) == Some(false);
                !opted_out && self.source_installed(root, source)
            }
        }
    }

    fn is_unlocked(&self, root: &Path, source: VaultLoginSource) -> bool {
        match source {
            VaultLoginSource::Local => true,
            VaultLoginSource::OnePassword => {
                !self.service_account_token(root).is_empty()
                    || self.live_token(root, source, false).is_some()
            }
            VaultLoginSource::Bitwarden => self.live_token(root, source, false).is_some(),
        }
    }

    /// Status rows for the local vault plus both external managers (matching `vault.sources`).
    pub fn sources(&self, root: &Path) -> Vec<VaultSourceStatus> {
        VaultLoginSource::ALL
            .into_iter()
            .map(|source| match source {
                VaultLoginSource::Local => VaultSourceStatus {
                    name: source.name().to_owned(),
                    display_name: source.display_name().to_owned(),
                    enabled: true,
                    needs_unlock: false,
                    unlocked: true,
                    installed: true,
                },
                _ => {
                    let installed = self.source_installed(root, source);
                    let enabled = self.source_enabled(root, source);
                    VaultSourceStatus {
                        name: source.name().to_owned(),
                        display_name: source.display_name().to_owned(),
                        enabled,
                        needs_unlock: true,
                        unlocked: self.is_unlocked(root, source),
                        installed,
                    }
                }
            })
            .collect()
    }

    pub fn source_status(&self, root: &Path, name: &str) -> Option<VaultSourceStatus> {
        let source = VaultLoginSource::from_name(name)?;
        self.sources(root)
            .into_iter()
            .find(|row| row.name == source.name())
    }

    /// Enable/disable an external login manager (`vault.<name>.enabled`). Disabling also locks
    /// the manager's in-memory session after the config write succeeds.
    pub fn set_source_enabled(&self, root: &Path, name: &str, enabled: bool) -> Result<(), String> {
        let source = VaultLoginSource::from_name(name)
            .filter(|source| source.needs_unlock())
            .ok_or_else(|| format!("unknown vault source: {name}"))?;
        let raw = profile_config::read_config(root).map_err(|error| format!("{error:#}"))?;
        let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let vault_is_object = parsed.get("vault").is_none_or(Value::is_object);
        let updated = if vault_is_object {
            if enabled {
                document::unset_text(&raw, &format!("vault.{}.enabled", source.name()))
                    .map_err(|error| format!("{error:#}"))?
                    .unwrap_or(raw.clone())
            } else {
                document::set_text(
                    &raw,
                    &format!("vault.{}.enabled", source.name()),
                    &Value::Bool(false),
                    false,
                )
                .map_err(|error| format!("{error:#}"))?
            }
        } else {
            // A hand-edited scalar `vault: true` must not crash the toggle: coerce the section to
            // a mapping preserving any other object fields we can read (none for scalars).
            let mut vault = parsed
                .get("vault")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut section = vault
                .get(source.name())
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if enabled {
                section.remove("enabled");
            } else {
                section.insert("enabled".to_owned(), Value::Bool(false));
            }
            vault.insert(source.name().to_owned(), Value::Object(section));
            document::set_text(&raw, "vault", &Value::Object(vault), true)
                .map_err(|error| format!("{error:#}"))?
        };
        profile_config::write_config_text(root, &updated).map_err(|error| format!("{error:#}"))?;
        if !enabled {
            self.lock(root, Some(source.name()));
        }
        Ok(())
    }

    fn run(&self, request: CommandRequest) -> CommandOutput {
        self.runner.run(&request)
    }

    fn op_env(&self, root: &Path, session_token: Option<&str>) -> BTreeMap<String, String> {
        let cfg = source_config(root, VaultLoginSource::OnePassword);
        let mut source_env = process_env();
        let token_env = cfg
            .get("service_account_token_env")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("OP_SERVICE_ACCOUNT_TOKEN");
        if let Some(token) = profile_secret_with_process(root, token_env) {
            source_env.insert(token_env.to_owned(), token.clone());
            source_env.insert("OP_SERVICE_ACCOUNT_TOKEN".to_owned(), token);
        }
        for key in ["OP_SESSION", "OP_ACCOUNT"] {
            if let Some(value) = profile_secret_with_process(root, key) {
                source_env.insert(key.to_owned(), value);
            }
        }
        let account = cfg
            .get("account")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut extra = BTreeMap::new();
        if let Some(token) = session_token {
            let key = if account.is_empty() {
                "OP_SESSION".to_owned()
            } else {
                format!("OP_SESSION_{account}")
            };
            extra.insert(key, token.to_owned());
        }
        if !account.is_empty() {
            extra.insert("OP_ACCOUNT".to_owned(), account.to_owned());
        }
        build_minimal_provider_env(&source_env, OP_ENV_ALLOW, &extra)
    }

    fn bw_env(
        &self,
        session_token: Option<&str>,
        extra: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let source_env = process_env();
        let mut extra = extra.clone();
        if let Some(token) = session_token {
            extra.insert("BW_SESSION".to_owned(), token.to_owned());
        }
        build_minimal_provider_env(&source_env, BW_ENV_ALLOW, &extra)
    }

    fn run_op(&self, root: &Path, session_token: Option<&str>, args: &[&str]) -> CommandOutput {
        let program = source_binary(root, VaultLoginSource::OnePassword)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| OP_BINARY.to_owned());
        self.run(CommandRequest {
            program,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: self.op_env(root, session_token),
            timeout: Duration::from_secs_f64(CLI_TIMEOUT_SECS),
            max_output_bytes: MAX_OUTPUT_BYTES,
            label: "op".to_owned(),
            stdin: None,
        })
    }

    fn run_bw(
        &self,
        root: &Path,
        session_token: Option<&str>,
        args: &[&str],
        extra_env: BTreeMap<String, String>,
    ) -> CommandOutput {
        let program = source_binary(root, VaultLoginSource::Bitwarden)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| BW_BINARY.to_owned());
        self.run(CommandRequest {
            program,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: self.bw_env(session_token, &extra_env),
            timeout: Duration::from_secs_f64(CLI_TIMEOUT_SECS),
            max_output_bytes: MAX_OUTPUT_BYTES,
            label: "bw".to_owned(),
            stdin: None,
        })
    }

    fn ensure_source_usable(
        &self,
        root: &Path,
        source: VaultLoginSource,
    ) -> Result<(), VaultResolveError> {
        if !self.source_enabled(root, source) {
            return Err(VaultResolveError::NotFound);
        }
        Ok(())
    }

    fn op_list_raw(&self, root: &Path) -> Result<Vec<Value>, VaultResolveError> {
        if !self.source_enabled(root, VaultLoginSource::OnePassword) {
            return Err(VaultResolveError::NotFound);
        }
        let session = if self.service_account_token(root).is_empty() {
            Some(
                self.live_token(root, VaultLoginSource::OnePassword, true)
                    .ok_or(VaultResolveError::Locked {
                        source: VaultLoginSource::OnePassword,
                    })?,
            )
        } else {
            None
        };
        let output = self.run_op(
            root,
            session.as_deref(),
            &["item", "list", "--categories", "Login", "--format", "json"],
        );
        if output.timed_out {
            return Err(VaultResolveError::Failed("op timed out".to_owned()));
        }
        if output.spawn_error.is_some() {
            return Err(VaultResolveError::Failed(
                "1Password CLI (op) not found — install it or set vault.onepassword.binary_path"
                    .to_owned(),
            ));
        }
        if output.status != 0 {
            let stderr = bounded_scrub(&output.stderr_lossy(), None).to_ascii_lowercase();
            if self.service_account_token(root).is_empty()
                && (stderr.contains("session")
                    || stderr.contains("sign in")
                    || stderr.contains("not signed in"))
            {
                self.lock(root, Some("onepassword"));
                return Err(VaultResolveError::Locked {
                    source: VaultLoginSource::OnePassword,
                });
            }
            return Err(VaultResolveError::Failed(
                "1Password list failed; check `op` authentication".to_owned(),
            ));
        }
        let value: Value = serde_json::from_str(output.stdout_lossy().trim()).map_err(|_| {
            VaultResolveError::Failed("1Password returned an unexpected response".to_owned())
        })?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    fn op_item_meta(item: &Value) -> Option<(VaultItemMeta, String)> {
        let id = item.get("id").and_then(Value::as_str)?.trim();
        if id.is_empty() {
            return None;
        }
        let vault_id = item
            .get("vault")
            .and_then(Value::as_object)
            .and_then(|vault| vault.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let mut origins = Vec::new();
        for url in item
            .get("urls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(href) = url.get("href").and_then(Value::as_str) else {
                continue;
            };
            let Ok(origin) = normalize_origin(href) else {
                continue;
            };
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        let origin = origins.first()?.clone();
        let allowed: Vec<String> = {
            let web: Vec<String> = origins
                .iter()
                .filter(|origin| origin.starts_with("http://") || origin.starts_with("https://"))
                .cloned()
                .collect();
            if web.is_empty() {
                vec![origin.clone()]
            } else {
                web
            }
        };
        let username = item
            .get("additional_information")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let label = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&origin)
            .to_owned();
        Some((
            VaultItemMeta {
                id: format!("op:{id}"),
                kind: "login".to_owned(),
                label,
                origin: Some(origin),
                created_at: item
                    .get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                identifier_type: username.as_ref().map(|_| "username".to_owned()),
                identifier: username,
                has_otp: false,
                allowed_origins: allowed,
            },
            vault_id,
        ))
    }

    fn bw_list_raw(&self, root: &Path) -> Result<Vec<Value>, VaultResolveError> {
        if !self.source_enabled(root, VaultLoginSource::Bitwarden) {
            return Err(VaultResolveError::NotFound);
        }
        let session = self
            .live_token(root, VaultLoginSource::Bitwarden, true)
            .ok_or(VaultResolveError::Locked {
                source: VaultLoginSource::Bitwarden,
            })?;
        let output = self.run_bw(
            root,
            Some(&session),
            &["list", "items", "--nointeraction"],
            BTreeMap::new(),
        );
        if output.timed_out {
            return Err(VaultResolveError::Failed("bw timed out".to_owned()));
        }
        if output.spawn_error.is_some() {
            return Err(VaultResolveError::Failed(
                "Bitwarden CLI (bw) not found — install it or set vault.bitwarden.binary_path"
                    .to_owned(),
            ));
        }
        if output.status != 0 {
            let stderr = bounded_scrub(&output.stderr_lossy(), Some(&session)).to_ascii_lowercase();
            if stderr.contains("locked") || stderr.contains("session") {
                self.lock(root, Some("bitwarden"));
                return Err(VaultResolveError::Locked {
                    source: VaultLoginSource::Bitwarden,
                });
            }
            return Err(VaultResolveError::Failed(
                "Bitwarden list failed; check `bw` authentication".to_owned(),
            ));
        }
        let value: Value = serde_json::from_str(output.stdout_lossy().trim()).map_err(|_| {
            VaultResolveError::Failed("Bitwarden returned an unexpected response".to_owned())
        })?;
        Ok(value.as_array().cloned().unwrap_or_default())
    }

    fn bw_item_meta(item: &Value) -> Option<VaultItemMeta> {
        if item.get("type").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let login = item.get("login").and_then(Value::as_object)?;
        let id = item.get("id").and_then(Value::as_str)?.trim();
        if id.is_empty() {
            return None;
        }
        let mut origins = Vec::new();
        for uri in login
            .get("uris")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if uri.get("match").and_then(Value::as_i64) == Some(5) {
                continue;
            }
            let Some(raw) = uri.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Ok(origin) = normalize_origin(raw) else {
                continue;
            };
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        let origin = origins.first()?.clone();
        let web: Vec<String> = origins
            .iter()
            .filter(|origin| origin.starts_with("http://") || origin.starts_with("https://"))
            .cloned()
            .collect();
        let allowed = if web.is_empty() {
            vec![origin.clone()]
        } else {
            web
        };
        let username = login
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let label = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&origin)
            .to_owned();
        Some(VaultItemMeta {
            id: format!("bw:{id}"),
            kind: "login".to_owned(),
            label,
            origin: Some(origin),
            created_at: item
                .get("creationDate")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            identifier_type: username.as_ref().map(|_| "username".to_owned()),
            identifier: username,
            has_otp: false,
            allowed_origins: allowed,
        })
    }

    /// Metadata-only listing across the local vault and every enabled, unlocked manager.
    pub fn list_items(&self, root: &Path) -> Result<Vec<ListedVaultItem>, VaultResolveError> {
        let mut out = Vec::new();
        let store = VaultStore::new(root);
        let local = store
            .list_items()
            .map_err(|error| VaultResolveError::Failed(error.to_string()))?;
        out.extend(local.into_iter().map(|meta| ListedVaultItem {
            backend: VaultLoginSource::Local.name().to_owned(),
            meta,
        }));
        if self.source_enabled(root, VaultLoginSource::OnePassword)
            && self.is_unlocked(root, VaultLoginSource::OnePassword)
            && let Ok(items) = self.op_list_raw(root)
        {
            for item in items {
                if let Some((meta, _)) = Self::op_item_meta(&item) {
                    out.push(ListedVaultItem {
                        backend: VaultLoginSource::OnePassword.name().to_owned(),
                        meta,
                    });
                }
            }
        }
        if self.source_enabled(root, VaultLoginSource::Bitwarden)
            && self.is_unlocked(root, VaultLoginSource::Bitwarden)
            && let Ok(items) = self.bw_list_raw(root)
        {
            for item in items {
                if let Some(meta) = Self::bw_item_meta(&item) {
                    out.push(ListedVaultItem {
                        backend: VaultLoginSource::Bitwarden.name().to_owned(),
                        meta,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Look up one handle's metadata across the local vault and enabled managers.
    pub fn lookup_meta(
        &self,
        root: &Path,
        handle: &str,
    ) -> Result<Option<ListedVaultItem>, VaultResolveError> {
        let source = VaultLoginSource::from_handle(handle);
        match source {
            VaultLoginSource::Local => {
                let store = VaultStore::new(root);
                let meta = store
                    .get_meta(handle)
                    .map_err(|error| VaultResolveError::Failed(error.to_string()))?;
                Ok(meta.map(|meta| ListedVaultItem {
                    backend: source.name().to_owned(),
                    meta,
                }))
            }
            VaultLoginSource::OnePassword => {
                self.ensure_source_usable(root, source)?;
                if !self.is_unlocked(root, source) {
                    return Err(VaultResolveError::Locked { source });
                }
                let items = self.op_list_raw(root)?;
                Ok(items
                    .iter()
                    .filter_map(Self::op_item_meta)
                    .find(|(meta, _)| meta.id == handle)
                    .map(|(meta, _)| ListedVaultItem {
                        backend: source.name().to_owned(),
                        meta,
                    }))
            }
            VaultLoginSource::Bitwarden => {
                self.ensure_source_usable(root, source)?;
                if !self.is_unlocked(root, source) {
                    return Err(VaultResolveError::Locked { source });
                }
                let items = self.bw_list_raw(root)?;
                Ok(items
                    .iter()
                    .filter_map(Self::bw_item_meta)
                    .find(|meta| meta.id == handle)
                    .map(|meta| ListedVaultItem {
                        backend: source.name().to_owned(),
                        meta,
                    }))
            }
        }
    }

    fn op_resolve(
        &self,
        root: &Path,
        handle: &str,
        kind: &str,
    ) -> Result<String, VaultResolveError> {
        self.ensure_source_usable(root, VaultLoginSource::OnePassword)?;
        let session = if self.service_account_token(root).is_empty() {
            Some(
                self.live_token(root, VaultLoginSource::OnePassword, true)
                    .ok_or(VaultResolveError::Locked {
                        source: VaultLoginSource::OnePassword,
                    })?,
            )
        } else {
            None
        };
        let items = self.op_list_raw(root)?;
        let Some((_, vault_id)) = items
            .iter()
            .filter_map(Self::op_item_meta)
            .find(|(meta, _)| meta.id == handle)
        else {
            return Err(VaultResolveError::NotFound);
        };
        let item_id = handle.trim_start_matches("op:");
        let mut args: Vec<&str> = vec!["item", "get"];
        let vault_arg;
        if !vault_id.is_empty() {
            args.push(item_id);
            args.push("--vault");
            vault_arg = vault_id;
            args.push(&vault_arg);
        } else {
            args.push(item_id);
        }
        if kind == "otp" {
            args.push("--otp");
        } else {
            args.extend(["--fields", "label=password", "--reveal"]);
        }
        let output = self.run_op(root, session.as_deref(), &args);
        if output.timed_out {
            return Err(VaultResolveError::Failed("op timed out".to_owned()));
        }
        if output.spawn_error.is_some() {
            return Err(VaultResolveError::Failed(
                "1Password CLI (op) not found — install it or set vault.onepassword.binary_path"
                    .to_owned(),
            ));
        }
        if output.status != 0 {
            let stderr = bounded_scrub(&output.stderr_lossy(), None).to_ascii_lowercase();
            if self.service_account_token(root).is_empty()
                && (stderr.contains("session")
                    || stderr.contains("sign in")
                    || stderr.contains("not signed in"))
            {
                self.lock(root, Some("onepassword"));
                return Err(VaultResolveError::Locked {
                    source: VaultLoginSource::OnePassword,
                });
            }
            return Err(VaultResolveError::Failed(
                "1Password could not resolve this login".to_owned(),
            ));
        }
        let value = output
            .stdout_lossy()
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if kind != "otp" && value.is_empty() {
            return Err(VaultResolveError::Failed(
                "1Password returned an empty value".to_owned(),
            ));
        }
        Ok(value)
    }

    fn bw_resolve(
        &self,
        root: &Path,
        handle: &str,
        kind: &str,
    ) -> Result<String, VaultResolveError> {
        self.ensure_source_usable(root, VaultLoginSource::Bitwarden)?;
        let session = self
            .live_token(root, VaultLoginSource::Bitwarden, true)
            .ok_or(VaultResolveError::Locked {
                source: VaultLoginSource::Bitwarden,
            })?;
        // Verify the handle still exists in the listing before any secret read.
        let items = self.bw_list_raw(root)?;
        if !items
            .iter()
            .filter_map(Self::bw_item_meta)
            .any(|meta| meta.id == handle)
        {
            return Err(VaultResolveError::NotFound);
        }
        let item_id = handle.trim_start_matches("bw:");
        let output = self.run_bw(
            root,
            Some(&session),
            &["get", kind, item_id, "--nointeraction"],
            BTreeMap::new(),
        );
        if output.timed_out {
            return Err(VaultResolveError::Failed("bw timed out".to_owned()));
        }
        if output.status != 0 {
            let stderr = bounded_scrub(&output.stderr_lossy(), Some(&session)).to_ascii_lowercase();
            if stderr.contains("locked") || stderr.contains("session") {
                self.lock(root, Some("bitwarden"));
                return Err(VaultResolveError::Locked {
                    source: VaultLoginSource::Bitwarden,
                });
            }
            return Err(VaultResolveError::Failed(
                "Bitwarden could not resolve this login".to_owned(),
            ));
        }
        let value = output
            .stdout_lossy()
            .trim_end_matches(['\r', '\n'])
            .to_owned();
        if kind != "totp" && value.is_empty() {
            return Err(VaultResolveError::Failed(
                "Bitwarden returned an empty value".to_owned(),
            ));
        }
        Ok(value)
    }

    /// Resolve one login's server-side secret payload. Values are registered for exact-value
    /// redaction; callers must never return them in RPC/tool results, logs or exceptions.
    pub fn resolve_secret(
        &self,
        root: &Path,
        handle: &str,
    ) -> Result<BTreeMap<String, String>, VaultResolveError> {
        let source = VaultLoginSource::from_handle(handle);
        let mut secret = match source {
            VaultLoginSource::Local => {
                let store = VaultStore::new(root);
                let found = store.resolve_secret(handle).map_err(|error| match error {
                    super::VaultError::MissingSecret(_) => VaultResolveError::NotFound,
                    other => VaultResolveError::Failed(other.to_string()),
                })?;
                found
            }
            VaultLoginSource::OnePassword => {
                let password = self.op_resolve(root, handle, "password")?;
                let mut map = BTreeMap::new();
                map.insert("password".to_owned(), password);
                map
            }
            VaultLoginSource::Bitwarden => {
                let password = self.bw_resolve(root, handle, "password")?;
                let mut map = BTreeMap::new();
                map.insert("password".to_owned(), password);
                map
            }
        };
        for value in secret.values() {
            register_secret_value(value);
            register_secret_value_for(&canonical_root(root), value);
        }
        // Keep the map's values registered even after moving out.
        if secret.is_empty() {
            secret.insert("password".to_owned(), String::new());
        }
        Ok(secret)
    }

    /// Resolve a current TOTP code for a login that stores one, or `None`.
    pub fn resolve_otp(&self, root: &Path, handle: &str) -> Option<String> {
        let source = VaultLoginSource::from_handle(handle);
        match source {
            VaultLoginSource::Local => {
                let store = VaultStore::new(root);
                let secret = store.resolve_secret(handle).ok()?;
                let seed = secret.get("otp_secret")?;
                let code = totp_now(seed, None).ok()?;
                Some(code)
            }
            VaultLoginSource::OnePassword => {
                let code = self.op_resolve(root, handle, "otp").ok()?;
                code.chars()
                    .all(|ch| ch.is_ascii_digit())
                    .then_some(code)
                    .filter(|code| !code.is_empty())
            }
            VaultLoginSource::Bitwarden => {
                let code = self.bw_resolve(root, handle, "totp").ok()?;
                code.chars()
                    .all(|ch| ch.is_ascii_digit())
                    .then_some(code)
                    .filter(|code| !code.is_empty())
            }
        }
    }

    /// Unlock an external manager with its master password, consumed only by the manager CLI
    /// (stdin or a child-only env var; never argv, never stored on disk, never logged).
    pub fn unlock(&self, root: &Path, name: &str, password: &str) -> Result<(), String> {
        let source = VaultLoginSource::from_name(name)
            .filter(|source| source.needs_unlock())
            .ok_or_else(|| format!("{name} is not an enabled password manager"))?;
        if !self.source_enabled(root, source) {
            return Err(format!("{name} is not an enabled password manager"));
        }
        if password.is_empty() {
            return Err("master password is required".to_owned());
        }
        let generation = self.begin_unlock(root, source);
        match source {
            VaultLoginSource::OnePassword => {
                let program = source_binary(root, source)
                    .map(|path| path.display().to_string())
                    .ok_or_else(|| {
                        "1Password CLI (op) not found — install it or set vault.onepassword.binary_path"
                            .to_owned()
                    })?;
                let cfg = source_config(root, source);
                let account = cfg
                    .get("account")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let mut args = vec!["signin".to_owned(), "--raw".to_owned()];
                if !account.is_empty() {
                    args.push("--account".to_owned());
                    args.push(account.to_owned());
                }
                let output = self.run(CommandRequest {
                    program,
                    args,
                    env: self.op_env(root, None),
                    timeout: Duration::from_secs_f64(CLI_TIMEOUT_SECS),
                    max_output_bytes: MAX_OUTPUT_BYTES,
                    label: "op".to_owned(),
                    stdin: Some(format!("{password}\n").into_bytes()),
                });
                let token = output.stdout_lossy().trim().to_owned();
                if output.timed_out {
                    return Err("1Password unlock timed out".to_owned());
                }
                if output.spawn_error.is_some() {
                    return Err("1Password CLI (op) could not be invoked".to_owned());
                }
                if output.status != 0 || token.is_empty() {
                    let detail = bounded_scrub(&output.stderr_lossy(), Some(password));
                    return Err(format!(
                        "1Password unlock failed: {}",
                        if detail.is_empty() {
                            "no session token"
                        } else {
                            &detail
                        }
                    ));
                }
                if !self.commit_token(root, source, token, generation) {
                    return Err("1Password was locked while unlocking; try again".to_owned());
                }
                Ok(())
            }
            VaultLoginSource::Bitwarden => {
                let program = source_binary(root, source)
                    .map(|path| path.display().to_string())
                    .ok_or_else(|| {
                        "Bitwarden CLI (bw) not found — install it or set vault.bitwarden.binary_path"
                            .to_owned()
                    })?;
                let extra = BTreeMap::from([(BW_MASTER_ENV.to_owned(), password.to_owned())]);
                let output = self.run(CommandRequest {
                    program,
                    args: vec![
                        "unlock".to_owned(),
                        "--raw".to_owned(),
                        "--nointeraction".to_owned(),
                        "--passwordenv".to_owned(),
                        BW_MASTER_ENV.to_owned(),
                    ],
                    env: self.bw_env(None, &extra),
                    timeout: Duration::from_secs_f64(CLI_TIMEOUT_SECS),
                    max_output_bytes: MAX_OUTPUT_BYTES,
                    label: "bw".to_owned(),
                    stdin: None,
                });
                let token = output.stdout_lossy().trim().to_owned();
                if output.timed_out {
                    return Err("Bitwarden unlock timed out".to_owned());
                }
                if output.spawn_error.is_some() {
                    return Err("Bitwarden CLI (bw) could not be invoked".to_owned());
                }
                if output.status != 0 || token.is_empty() {
                    let mut detail = bounded_scrub(&output.stderr_lossy(), Some(password));
                    if detail.to_ascii_lowercase().contains("not logged in") {
                        detail =
                            "not logged in — run `bw login` once in a terminal first".to_owned();
                    }
                    return Err(format!(
                        "Bitwarden unlock failed: {}",
                        if detail.is_empty() {
                            "no session key"
                        } else {
                            &detail
                        }
                    ));
                }
                if !self.commit_token(root, source, token, generation) {
                    return Err("Bitwarden was locked while unlocking; try again".to_owned());
                }
                Ok(())
            }
            VaultLoginSource::Local => unreachable!("local has no master password"),
        }
    }

    /// Forget one manager's session token (or every external manager when `name` is None).
    pub fn lock(&self, root: &Path, name: Option<&str>) {
        let mut state = lock_state(&self.sessions);
        let root_key = canonical_root(root);
        let names: Vec<String> = match name {
            Some(name) => vec![name.to_owned()],
            None => VaultLoginSource::ALL
                .into_iter()
                .filter(|source| source.needs_unlock())
                .map(|source| source.name().to_owned())
                .collect(),
        };
        for backend in names {
            let key = SessionKey {
                root: root_key.clone(),
                backend,
            };
            state.forget(&key);
        }
    }

    /// Process-shutdown reset for every profile's session tokens.
    pub fn lock_all(&self) {
        let mut state = lock_state(&self.sessions);
        let keys: Vec<SessionKey> = state
            .tokens
            .keys()
            .chain(state.owners.keys())
            .cloned()
            .collect();
        for key in keys {
            state.forget(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeRunner {
        replies: Mutex<VecDeque<CommandOutput>>,
        seen: Mutex<Vec<CommandRequest>>,
    }

    impl FakeRunner {
        fn new(replies: Vec<CommandOutput>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn requests(&self) -> Vec<CommandRequest> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, request: &CommandRequest) -> CommandOutput {
            self.seen.lock().unwrap().push(request.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| output(1, "", "no reply"))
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

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let bw = temp.path().join("bw");
        let op = temp.path().join("op");
        std::fs::write(&bw, "#!/bin/sh\n").unwrap();
        std::fs::write(&op, "#!/bin/sh\n").unwrap();
        std::fs::write(
            root.join("config.yaml"),
            format!(
                "vault:\n  bitwarden:\n    binary_path: {}\n  onepassword:\n    binary_path: {}\n",
                bw.display(),
                op.display()
            ),
        )
        .unwrap();
        (temp, root, bw)
    }

    #[test]
    fn bitwarden_unlock_list_resolve_lock_and_password_channel() {
        let (_temp, root, _bw) = fixture();
        let list_json = r#"[{"id":"item1","type":1,"name":"Example","creationDate":"2026-01-01T00:00:00Z","login":{"username":"me@example.com","uris":[{"uri":"https://example.com/login"}]}}]"#;
        let runner = FakeRunner::new(vec![
            output(0, "bw-session-token\n", ""),
            output(0, list_json, ""),
            output(0, list_json, ""),
            output(0, list_json, ""),
            output(0, "correct-horse-battery\n", ""),
        ]);
        let runtime = VaultRuntime::with_runner(runner.clone());
        let sources = runtime.sources(&root);
        let bw = sources.iter().find(|row| row.name == "bitwarden").unwrap();
        assert!(bw.installed);
        assert!(bw.enabled);
        assert!(!bw.unlocked);

        // Locked manager: listing still works locally and metadata lookup is refused as locked.
        let listed = runtime.list_items(&root).unwrap();
        assert!(listed.is_empty());
        assert!(matches!(
            runtime.resolve_secret(&root, "bw:item1"),
            Err(VaultResolveError::Locked {
                source: VaultLoginSource::Bitwarden
            })
        ));

        let master = "master-password-9000";
        runtime.unlock(&root, "bitwarden", master).unwrap();
        let requests = runner.requests();
        assert_eq!(requests[0].args[0], "unlock");
        assert!(!requests[0].args.iter().any(|arg| arg.contains(master)));
        assert!(!requests[0].program.contains(master));
        assert_eq!(
            requests[0].env.get("HERMES_BW_MASTER").map(String::as_str),
            Some(master)
        );
        assert!(runtime.sources(&root)[2].unlocked);

        let listed = runtime.list_items(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].backend, "bitwarden");
        assert_eq!(listed[0].meta.id, "bw:item1");
        assert_eq!(
            listed[0].meta.origin.as_deref(),
            Some("https://example.com")
        );
        assert!(!listed[0].to_json().to_string().contains("password"));
        let meta = runtime.lookup_meta(&root, "bw:item1").unwrap().unwrap();
        assert_eq!(meta.meta.identifier.as_deref(), Some("me@example.com"));

        let secret = runtime.resolve_secret(&root, "bw:item1").unwrap();
        assert_eq!(secret["password"], "correct-horse-battery");
        let requests = runner.requests();
        assert!(
            requests
                .iter()
                .filter(|request| request.args.first().map(String::as_str) == Some("list"))
                .all(|request| request.env.get("BW_SESSION").map(String::as_str)
                    == Some("bw-session-token"))
        );
        assert!(!format!("{requests:?}").contains("master-password-9000"));

        runtime.lock(&root, Some("bitwarden"));
        assert!(matches!(
            runtime.resolve_secret(&root, "bw:item1"),
            Err(VaultResolveError::Locked { .. })
        ));
    }

    #[test]
    fn onepassword_unlock_uses_stdin_and_never_argv() {
        let (_temp, root, _bw) = fixture();
        let list_json = r#"[{"id":"opitem","title":"Example","additional_information":"me@example.com","urls":[{"href":"https://example.com"}],"vault":{"id":"vault1"},"created_at":"2026-01-01"}]"#;
        let runner = FakeRunner::new(vec![
            output(0, "op-session-token\n", ""),
            output(0, list_json, ""),
            output(0, list_json, ""),
            output(0, "op-password-value\n", ""),
        ]);
        let runtime = VaultRuntime::with_runner(runner.clone());
        let master = "op-master-password-123";
        runtime.unlock(&root, "onepassword", master).unwrap();
        let requests = runner.requests();
        assert_eq!(requests[0].args, vec!["signin", "--raw"]);
        assert_eq!(
            requests[0].stdin.as_deref(),
            Some(format!("{master}\n").as_bytes())
        );
        assert!(!format!("{requests:?}").contains(master));

        let listed = runtime.list_items(&root).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].meta.id, "op:opitem");
        let secret = runtime.resolve_secret(&root, "op:opitem").unwrap();
        assert_eq!(secret["password"], "op-password-value");
        let requests = runner.requests();
        let get = requests
            .iter()
            .find(|request| {
                request.args.first().map(String::as_str) == Some("item")
                    && request.args.get(1).map(String::as_str) == Some("get")
            })
            .unwrap();
        assert!(get.args.contains(&"vault1".to_owned()));
        assert!(get.args.contains(&"--reveal".to_owned()));
    }

    #[test]
    fn source_toggle_writes_config_coerces_scalar_and_locks() {
        let (_temp, root, bw) = fixture();
        let runtime = VaultRuntime::new();
        runtime
            .set_source_enabled(&root, "bitwarden", false)
            .unwrap();
        let raw = profile_config::read_config(&root).unwrap();
        let parsed = document::parse_document(&raw).unwrap();
        assert_eq!(parsed["vault"]["bitwarden"]["enabled"], false);
        let row = runtime.source_status(&root, "bitwarden").unwrap();
        assert!(row.installed);
        assert!(!row.enabled);
        runtime
            .set_source_enabled(&root, "bitwarden", true)
            .unwrap();
        let raw = profile_config::read_config(&root).unwrap();
        let parsed = document::parse_document(&raw).unwrap();
        assert!(parsed["vault"]["bitwarden"].get("enabled").is_none());
        assert!(runtime.source_status(&root, "bitwarden").unwrap().enabled);

        // Hand-edited scalar `vault: true` is coerced rather than crashing the toggle.
        let temp = tempfile::tempdir().unwrap();
        let scalar_root = temp.path().join("scalar");
        std::fs::create_dir_all(&scalar_root).unwrap();
        std::fs::write(
            scalar_root.join("config.yaml"),
            format!("vault: true\n# keep comment\n"),
        )
        .unwrap();
        // Ensure detection via PATH is not relied upon: install a fake `bw` in a temp PATH is
        // process-global, so only assert the config write succeeds and the toggle round-trips.
        runtime
            .set_source_enabled(&scalar_root, "bitwarden", false)
            .unwrap();
        let raw = profile_config::read_config(&scalar_root).unwrap();
        let parsed = document::parse_document(&raw).unwrap();
        assert_eq!(parsed["vault"]["bitwarden"]["enabled"], false);
        assert!(raw.contains("# keep comment"));
        let _ = bw;
    }
}
