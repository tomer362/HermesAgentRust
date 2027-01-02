//! External secret sources (`agent/secret_sources/*` at pinned upstream).
//!
//! A secret source resolves credentials from an external secret manager (Bitwarden Secrets Manager,
//! 1Password, or a user helper command) into environment-shaped values *before* configuration and
//! tools read them. The contract mirrors upstream:
//!
//! * read-only, synchronous, never panics or prompts; failures go in [`FetchResult::error`] with an
//!   [`ErrorKind`] and remediation hint;
//! * process startup applies enabled sources through [`apply_all`] (mapped sources outrank bulk
//!   sources, first claim wins, `override_existing` never crosses sources, bootstrap-token and
//!   launch-only variables are protected, named profiles hydrate canonical credential aliases);
//! * values applied for a profile are published into a bounded in-memory overlay consulted by
//!   [`crate::credentials::ProfileEnv`] / [`crate::secret_refs::SecretResolver`] and registered in
//!   the exact-value redaction registry, never logged or written into `config.yaml`.
//!
//! Backends accept injectable executable runners and clock/sleeper seams so tests are deterministic
//! without real helper binaries, network access or sleeps.

pub mod bitwarden;
pub mod bws_install;
pub mod cache;
pub mod command;
pub mod lifecycle;
pub mod onepassword;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};

pub use bitwarden::BitwardenSource;
pub use command::{CommandRunner, CommandSource, SystemCommandRunner};
pub use lifecycle::{HydrationDelta, HydrationSnapshot};
pub use onepassword::OnePasswordSource;

pub const SECRET_SOURCE_API_VERSION: u32 = 1;
pub const DEFAULT_FETCH_TIMEOUT_SECONDS: f64 = 120.0;
pub const DEFAULT_CLI_TIMEOUT_SECONDS: f64 = 30.0;

/// Failure taxonomy shared by every backend (upstream `ErrorKind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorKind {
    NotConfigured,
    BinaryMissing,
    AuthFailed,
    AuthExpired,
    RefInvalid,
    Network,
    EmptyValue,
    Timeout,
    RateLimited,
    Internal,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::BinaryMissing => "binary_missing",
            Self::AuthFailed => "auth_failed",
            Self::AuthExpired => "auth_expired",
            Self::RefInvalid => "ref_invalid",
            Self::Network => "network",
            Self::EmptyValue => "empty_value",
            Self::Timeout => "timeout",
            Self::RateLimited => "rate_limited",
            Self::Internal => "internal",
        }
    }
}

/// Outcome of one source fetch. Never carries values in error/warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchResult {
    pub secrets: BTreeMap<String, String>,
    pub applied: Vec<String>,
    pub skipped: Vec<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub error_kind: Option<ErrorKind>,
    pub binary_path: Option<PathBuf>,
}

impl FetchResult {
    pub fn ok(&self) -> bool {
        self.error.is_none()
    }

    pub fn fail(&mut self, error: impl Into<String>, kind: ErrorKind) -> Self {
        self.error = Some(error.into());
        self.error_kind = Some(kind);
        self.clone()
    }
}

/// Per-fetch environment view and clock. The environment is the profile-scoped mapping built by the
/// orchestrator (profile `.env` over the process environment), never a mutation of the process env.
#[derive(Clone, Debug, Default)]
pub struct FetchContext {
    pub home_path: PathBuf,
    pub env: BTreeMap<String, String>,
    pub now_unix: f64,
}

impl FetchContext {
    pub fn new(
        home_path: impl Into<PathBuf>,
        env: BTreeMap<String, String>,
        now_unix: f64,
    ) -> Self {
        Self {
            home_path: home_path.into(),
            env,
            now_unix,
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }
}

/// Mapped sources bind explicit env names and outrank bulk sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceShape {
    Mapped,
    Bulk,
}

impl SourceShape {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mapped => "mapped",
            Self::Bulk => "bulk",
        }
    }
}

/// One external secret backend.
pub trait SecretSource: Send + Sync {
    fn name(&self) -> &str;
    fn label(&self) -> String {
        self.name().to_owned()
    }
    fn shape(&self) -> SourceShape;
    fn scheme(&self) -> Option<&str> {
        None
    }
    fn token_env_key(&self) -> Option<&str> {
        None
    }
    fn default_token_env(&self) -> &str {
        ""
    }
    fn override_existing_default(&self) -> bool {
        false
    }
    fn api_version(&self) -> u32 {
        SECRET_SOURCE_API_VERSION
    }

    fn is_enabled(&self, cfg: &Value) -> bool {
        cfg.as_object()
            .and_then(|map| map.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn token_env(&self, cfg: &Value) -> String {
        if let Some(key) = self.token_env_key()
            && let Some(value) = cfg
                .as_object()
                .and_then(|map| map.get(key))
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        {
            return value.trim().to_owned();
        }
        self.default_token_env().to_owned()
    }

    fn protected_env_vars(&self, cfg: &Value) -> BTreeSet<String> {
        let mut protected = BTreeSet::new();
        if self.token_env_key().is_some() {
            protected.insert(self.token_env(cfg));
        }
        protected
    }

    fn override_existing(&self, cfg: &Value) -> bool {
        cfg.as_object()
            .and_then(|map| map.get("override_existing"))
            .and_then(Value::as_bool)
            .unwrap_or_else(|| self.override_existing_default())
    }

    fn fetch_timeout_seconds(&self, cfg: &Value) -> f64 {
        let value = cfg
            .as_object()
            .and_then(|map| map.get("timeout_seconds"))
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
            })
            .unwrap_or(DEFAULT_FETCH_TIMEOUT_SECONDS);
        if value.is_finite() && value > 0.0 {
            value
        } else {
            DEFAULT_FETCH_TIMEOUT_SECONDS
        }
    }

    fn fetch(&self, cfg: &Value, ctx: &FetchContext) -> FetchResult;

    fn remediation_default(&self, kind: Option<ErrorKind>, cfg: &Value) -> String {
        let Some(kind) = kind else {
            return String::new();
        };
        let name = self.name();
        let token_env = self.token_env(cfg);
        let generic = match kind {
            ErrorKind::NotConfigured => {
                format!("Run `hermes secrets {name} setup` to finish configuration.")
            }
            ErrorKind::BinaryMissing => {
                format!("Run `hermes secrets {name} setup` to install the helper CLI.")
            }
            ErrorKind::AuthFailed => {
                format!(
                    "Credentials rejected — run `hermes secrets {name} setup` to re-authenticate."
                )
            }
            ErrorKind::AuthExpired => {
                format!(
                    "Credentials expired — run `hermes secrets {name} setup` to re-authenticate."
                )
            }
            ErrorKind::Network => {
                "Network problem reaching the secrets backend — check connectivity and retry."
                    .to_owned()
            }
            ErrorKind::Timeout => {
                format!("Backend was slow — raise secrets.{name}.timeout_seconds if this recurs.")
            }
            ErrorKind::RateLimited => {
                "Backend rate-limited the fetch — stagger restarts of profiles sharing one account."
                    .to_owned()
            }
            _ => String::new(),
        };
        if generic.is_empty() {
            generic
        } else {
            generic
                .replace("{name}", name)
                .replace("{token_env}", &token_env)
        }
    }

    fn remediation(&self, kind: Option<ErrorKind>, cfg: &Value) -> String {
        self.remediation_default(kind, cfg)
    }

    /// Static, non-network diagnostics for `doctor` / source status: safe messages only.
    fn diagnose(&self, _cfg: &Value, _ctx: &FetchContext) -> Vec<String> {
        Vec::new()
    }
}

/// Registration metadata + outcome for one configured source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceDescriptor {
    pub name: String,
    pub label: String,
    pub shape: SourceShape,
    pub scheme: Option<String>,
    pub token_env_key: Option<String>,
    pub default_token_env: String,
}

/// Ordered source registry with upstream registration validation.
#[derive(Clone, Default)]
pub struct SecretSourceRegistry {
    sources: Vec<Arc<dyn SecretSource>>,
}

impl SecretSourceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registry with the bundled Bitwarden, 1Password and command sources in registration order.
    pub fn builtin() -> Self {
        let mut registry = Self::new();
        let _ = registry.register(Arc::new(BitwardenSource::default()));
        let _ = registry.register(Arc::new(OnePasswordSource::default()));
        let _ = registry.register(Arc::new(CommandSource::default()));
        registry
    }

    /// Validate and register a source. Errors are safe, human-readable rejection reasons.
    pub fn register(&mut self, source: Arc<dyn SecretSource>) -> Result<(), String> {
        let name = source.name();
        if name.is_empty()
            || !name
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        {
            return Err(format!("invalid secret source name '{name}'"));
        }
        if source.api_version() != SECRET_SOURCE_API_VERSION {
            return Err(format!(
                "secret source '{name}' speaks API v{}, this build speaks v{SECRET_SOURCE_API_VERSION}",
                source.api_version()
            ));
        }
        if self.sources.iter().any(|existing| existing.name() == name) {
            return Err(format!("secret source '{name}' is already registered"));
        }
        if let Some(scheme) = source.scheme()
            && self
                .sources
                .iter()
                .any(|existing| existing.scheme() == Some(scheme))
        {
            return Err(format!(
                "secret source '{name}' scheme '{scheme}://' is already owned"
            ));
        }
        self.sources.push(source);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn SecretSource>> {
        self.sources
            .iter()
            .find(|source| source.name() == name)
            .cloned()
    }

    pub fn by_scheme(&self, scheme: &str) -> Option<Arc<dyn SecretSource>> {
        self.sources
            .iter()
            .find(|source| source.scheme() == Some(scheme))
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<dyn SecretSource>> {
        self.sources.clone()
    }

    pub fn descriptors(&self) -> Vec<SourceDescriptor> {
        self.sources
            .iter()
            .map(|source| SourceDescriptor {
                name: source.name().to_owned(),
                label: source.label(),
                shape: source.shape(),
                scheme: source.scheme().map(str::to_owned),
                token_env_key: source.token_env_key().map(str::to_owned),
                default_token_env: source.default_token_env().to_owned(),
            })
            .collect()
    }
}

/// Provenance record for one env variable the orchestrator set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedVar {
    pub name: String,
    pub source: String,
    pub shape: SourceShape,
    pub overrode_env: bool,
    pub authoritative: bool,
}

/// Outcome for one source within an apply pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceReport {
    pub name: String,
    pub label: String,
    pub result: FetchResult,
    pub applied: Vec<String>,
    pub skipped_existing: Vec<String>,
    pub skipped_claimed: Vec<String>,
    pub skipped_protected: Vec<String>,
    pub skipped_invalid: Vec<String>,
}

/// Merged outcome of one orchestrated apply pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub sources: Vec<SourceReport>,
    pub provenance: BTreeMap<String, AppliedVar>,
    pub conflicts: Vec<String>,
}

impl ApplyReport {
    pub fn applied_any(&self) -> bool {
        !self.provenance.is_empty()
    }
}

const LAUNCH_ONLY_ENV_KEYS: [&str; 4] = [
    "HERMES_MANAGED_DIR",
    "HERMES_HOME",
    "GATEWAY_STATUS_REPORT_URL",
    "HERMES_INSTALL_STATE_DIR",
];
const ALIAS_SUFFIXES: [&str; 5] = ["_API_KEY", "_TOKEN", "_SECRET", "_KEY", "_PASSWORD"];

pub fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_launch_only(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    LAUNCH_ONLY_ENV_KEYS.contains(&upper.as_str())
}

fn section<'a>(secrets_cfg: &'a Value, name: &str) -> &'a Value {
    static EMPTY: LazyLock<Value> = LazyLock::new(|| Value::Object(Map::new()));
    secrets_cfg
        .as_object()
        .and_then(|map| map.get(name))
        .unwrap_or(&EMPTY)
}

fn enabled_names(secrets_cfg: &Value, registry: &SecretSourceRegistry) -> Vec<String> {
    let available: BTreeMap<String, Arc<dyn SecretSource>> = registry
        .list()
        .into_iter()
        .map(|source| (source.name().to_owned(), source))
        .collect();
    let mut order: Vec<String> = Vec::new();
    if let Some(explicit) = secrets_cfg
        .as_object()
        .and_then(|map| map.get("sources"))
        .and_then(Value::as_array)
    {
        for name in explicit.iter().filter_map(Value::as_str) {
            if available.contains_key(name) && !order.iter().any(|existing| existing == name) {
                order.push(name.to_owned());
            }
        }
    }
    for name in available.keys() {
        if !order.iter().any(|existing| existing == name) {
            order.push(name.clone());
        }
    }
    order
        .into_iter()
        .filter(|name| {
            available
                .get(name)
                .is_some_and(|source| source.is_enabled(section(secrets_cfg, name)))
        })
        .collect()
}

fn fetch_with_timeout(source: Arc<dyn SecretSource>, cfg: Value, ctx: FetchContext) -> FetchResult {
    let timeout = source.fetch_timeout_seconds(&cfg);
    let (sender, receiver) = std::sync::mpsc::channel();
    let name = source.name().to_owned();
    let handle = std::thread::Builder::new()
        .name(format!("secret-src-{name}"))
        .spawn(move || {
            let result = source.fetch(&cfg, &ctx);
            let _ = sender.send(result);
        });
    match handle {
        Err(error) => {
            let mut result = FetchResult::default();
            result.fail(
                format!("could not start secret source fetch thread: {error}"),
                ErrorKind::Internal,
            )
        }
        Ok(_) => match receiver.recv_timeout(Duration::from_secs_f64(timeout)) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let mut result = FetchResult::default();
                result.fail(
                    format!(
                        "fetch exceeded {timeout:.0}s budget — startup continued without this source (raise secrets.{name}.timeout_seconds if the backend is just slow)"
                    ),
                    ErrorKind::Timeout,
                );
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let mut result = FetchResult::default();
                result.fail(
                    format!("secret source '{name}' terminated without a result"),
                    ErrorKind::Internal,
                );
                result
            }
        },
    }
}

fn preserve_existing_names(secrets_cfg: &Value) -> BTreeSet<String> {
    secrets_cfg
        .as_object()
        .and_then(|map| map.get("preserve_existing"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn active_profile_name(home_path: &Path, env: &BTreeMap<String, String>) -> String {
    if home_path
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == "profiles")
        && let Some(name) = home_path.file_name().and_then(|name| name.to_str())
        && !name.is_empty()
    {
        return name.to_owned();
    }
    for env_name in ["HERMES_PROFILE_NAME", "HERMES_PROFILE"] {
        if let Some(value) = env
            .get(env_name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty() && *value != "default")
        {
            return value.to_owned();
        }
    }
    String::new()
}

fn profile_alias_target(var: &str, profile: &str) -> Option<String> {
    if profile.is_empty() {
        return None;
    }
    let suffix = format!("_{}", profile.replace('-', "_").to_ascii_uppercase());
    let alias = var.strip_suffix(&suffix)?;
    if !alias.is_empty()
        && is_valid_env_name(alias)
        && ALIAS_SUFFIXES.iter().any(|ending| alias.ends_with(ending))
    {
        Some(alias.to_owned())
    } else {
        None
    }
}

fn overrides_existing(var: &str, override_existing: bool, preserve: &BTreeSet<String>) -> bool {
    override_existing && !preserve.contains(var)
}

struct Applier<'a> {
    env: &'a mut BTreeMap<String, String>,
    report: &'a mut ApplyReport,
    protected: BTreeSet<String>,
    preserve: BTreeSet<String>,
    claimed: BTreeMap<String, String>,
}

impl<'a> Applier<'a> {
    fn apply_source(
        &mut self,
        source: &Arc<dyn SecretSource>,
        cfg: &Value,
        result: FetchResult,
        profile: &str,
        supplied_directly: &BTreeSet<String>,
    ) {
        let mut sr = SourceReport {
            name: source.name().to_owned(),
            label: source.label(),
            result: result.clone(),
            applied: Vec::new(),
            skipped_existing: Vec::new(),
            skipped_claimed: Vec::new(),
            skipped_protected: Vec::new(),
            skipped_invalid: Vec::new(),
        };
        let failed = !result.ok();
        let entries = result.secrets.clone();
        self.report.sources.push(sr.clone());
        if failed {
            return;
        }
        let override_existing = source.override_existing(cfg);
        for (var, value) in entries {
            if !is_valid_env_name(&var) {
                sr.skipped_invalid.push(var);
                continue;
            }
            if self.try_apply(&mut sr, source, override_existing, &var, &value)
                && !profile.is_empty()
                && let Some(alias) = profile_alias_target(&var, profile)
                && !supplied_directly.contains(&alias)
                && !self.claimed.contains_key(&alias)
                && self.try_apply(&mut sr, source, override_existing, &alias, &value)
            {
                let warning =
                    format!("applied profile-scoped {var} as {alias} (active profile {profile:?})");
                sr.result.warnings.push(warning);
            }
        }
        // Replace the placeholder report entry with the enriched copy.
        if let Some(last) = self.report.sources.last_mut() {
            *last = sr;
        }
    }

    fn try_apply(
        &mut self,
        sr: &mut SourceReport,
        source: &Arc<dyn SecretSource>,
        override_existing: bool,
        var: &str,
        value: &str,
    ) -> bool {
        if !is_valid_env_name(var) {
            sr.skipped_invalid.push(var.to_owned());
            return false;
        }
        if self.protected.contains(var) || is_launch_only(var) {
            sr.skipped_protected.push(var.to_owned());
            return false;
        }
        if let Some(owner) = self.claimed.get(var) {
            sr.skipped_claimed.push(var.to_owned());
            self.report.conflicts.push(format!(
                "{var}: kept value from {owner}; {} also supplies it (first source wins — remove one binding or reorder secrets.sources)",
                source.name()
            ));
            return false;
        }
        let existed = self.env.get(var).is_some_and(|current| !current.is_empty());
        let authoritative = overrides_existing(var, override_existing, &self.preserve);
        if existed && !authoritative {
            sr.skipped_existing.push(var.to_owned());
            return false;
        }
        self.env.insert(var.to_owned(), value.to_owned());
        self.claimed
            .insert(var.to_owned(), source.name().to_owned());
        sr.applied.push(var.to_owned());
        self.report.provenance.insert(
            var.to_owned(),
            AppliedVar {
                name: var.to_owned(),
                source: source.name().to_owned(),
                shape: source.shape(),
                overrode_env: existed,
                authoritative,
            },
        );
        true
    }
}

/// Fetch from every enabled source and apply the merged result to `env` (upstream `apply_all`).
pub fn apply_all(
    secrets_cfg: &Value,
    home_path: &Path,
    env: &mut BTreeMap<String, String>,
    registry: &SecretSourceRegistry,
    now_unix: f64,
) -> ApplyReport {
    let mut report = ApplyReport::default();
    let enabled = enabled_names(secrets_cfg, registry);
    if enabled.is_empty() {
        return report;
    }
    let preserve = preserve_existing_names(secrets_cfg);
    let profile = if secrets_cfg
        .as_object()
        .and_then(|map| map.get("profile_alias"))
        .and_then(Value::as_bool)
        != Some(false)
    {
        active_profile_name(home_path, env)
    } else {
        String::new()
    };
    let sources: Vec<Arc<dyn SecretSource>> = enabled
        .iter()
        .filter_map(|name| registry.get(name))
        .collect();
    let mut ordered: Vec<Arc<dyn SecretSource>> = sources
        .iter()
        .filter(|source| source.shape() == SourceShape::Mapped)
        .cloned()
        .collect();
    ordered.extend(
        sources
            .iter()
            .filter(|source| source.shape() == SourceShape::Bulk)
            .cloned(),
    );
    let mut fetches: Vec<(Arc<dyn SecretSource>, Value, FetchResult)> = Vec::new();
    let mut protected = BTreeSet::new();
    for source in ordered {
        let cfg = section(secrets_cfg, source.name()).clone();
        let ctx = FetchContext::new(home_path, env.clone(), now_unix);
        let result = fetch_with_timeout(Arc::clone(&source), cfg.clone(), ctx);
        protected.extend(source.protected_env_vars(&cfg));
        fetches.push((source, cfg, result));
    }
    let supplied_directly: BTreeSet<String> = fetches
        .iter()
        .filter(|(_, _, result)| result.ok())
        .flat_map(|(_, _, result)| result.secrets.keys().cloned())
        .collect();
    let mut applier = Applier {
        env,
        report: &mut report,
        protected,
        preserve,
        claimed: BTreeMap::new(),
    };
    for (source, cfg, result) in fetches {
        applier.apply_source(&source, &cfg, result, &profile, &supplied_directly);
    }
    report
}

/// Static diagnostics for one source (never fetches or prints values).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceDiagnostic {
    pub name: String,
    pub label: String,
    pub enabled: bool,
    pub ok: bool,
    pub messages: Vec<String>,
}

/// Diagnose configured sources and malformed `secrets:` config shapes without running them.
pub fn diagnose_sources(
    secrets_cfg: &Value,
    home_path: &Path,
    env: BTreeMap<String, String>,
    registry: &SecretSourceRegistry,
    now_unix: f64,
) -> Vec<SourceDiagnostic> {
    let mut diagnostics = Vec::new();
    if !secrets_cfg.is_null() && !secrets_cfg.is_object() {
        diagnostics.push(SourceDiagnostic {
            name: "secrets".to_owned(),
            label: "secrets".to_owned(),
            enabled: false,
            ok: false,
            messages: vec!["secrets section must be a mapping".to_owned()],
        });
        return diagnostics;
    }
    if let Some(object) = secrets_cfg.as_object()
        && let Some(sources) = object.get("sources")
        && !sources.is_null()
        && !sources.is_array()
    {
        diagnostics.push(SourceDiagnostic {
            name: "secrets.sources".to_owned(),
            label: "secrets.sources".to_owned(),
            enabled: false,
            ok: false,
            messages: vec!["secrets.sources must be a list of source names".to_owned()],
        });
    }
    let ctx = FetchContext::new(home_path, env, now_unix);
    for source in registry.list() {
        let name = source.name();
        let section_value = section(secrets_cfg, name);
        let enabled = source.is_enabled(section_value);
        let messages = source.diagnose(section_value, &ctx);
        let ok = messages.is_empty();
        diagnostics.push(SourceDiagnostic {
            name: name.to_owned(),
            label: source.label(),
            enabled,
            ok,
            messages,
        });
    }
    diagnostics
}

// ---------------------------------------------------------------------------
// Per-profile applied value overlay (upstream env_loader `_SECRET_SOURCE_VALUES_BY_HOME`)
// ---------------------------------------------------------------------------

static APPLIED_VALUES: LazyLock<Mutex<BTreeMap<String, BTreeMap<String, String>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn profile_key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Publish (or replace) the values applied for one profile. Empty clears the overlay.
pub fn publish_applied_values(root: &Path, values: BTreeMap<String, String>) {
    let key = profile_key(root);
    let mut applied = APPLIED_VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if values.is_empty() {
        applied.remove(&key);
    } else {
        applied.insert(key, values);
    }
}

/// Look up an externally applied value for a profile. Never touches disk or the network.
pub fn lookup_applied_secret(root: &Path, name: &str) -> Option<String> {
    let key = profile_key(root);
    let applied = APPLIED_VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    applied
        .get(&key)
        .and_then(|values| values.get(name))
        .cloned()
}

/// Names externally applied for a profile (never values).
pub fn applied_secret_names(root: &Path) -> Vec<String> {
    let key = profile_key(root);
    let applied = APPLIED_VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    applied
        .get(&key)
        .map(|values| values.keys().cloned().collect())
        .unwrap_or_default()
}

/// Drop the applied snapshot for one profile and its source bookkeeping.
pub fn clear_applied_values(root: &Path) {
    let key = profile_key(root);
    let mut applied = APPLIED_VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    applied.remove(&key);
    lifecycle::forget(root);
}

/// Clear every profile's applied snapshot (tests / process reset).
pub fn clear_all_applied_values() {
    APPLIED_VALUES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    lifecycle::clear_all();
}

/// Revoke every externally applied value for one profile (overlay, redaction origin and source
/// bookkeeping) and return the names that had been applied. Used when a profile is torn down or
/// its sources are explicitly disabled.
pub fn revoke_profile_secret_sources(root: &Path) -> Vec<String> {
    let prior = applied_secret_names(root);
    let mut revoked = lifecycle::forget(root);
    if revoked.is_empty() {
        revoked = prior;
    }
    publish_applied_values(root, BTreeMap::new());
    crate::vault::publish_secret_source_values_for(
        &profile_key(root),
        "secret-sources",
        &BTreeMap::new(),
    );
    revoked
}

/// Value-free snapshot of one profile's hydration bookkeeping (source names, applied names and
/// last hydration timestamp).
pub fn hydration_snapshot(root: &Path) -> Option<HydrationSnapshot> {
    lifecycle::snapshot(root)
}

/// Build the profile-scoped environment view: process env overlaid with the profile dotenv layers
/// (the same merge `ProfileEnv` uses), never mutating the process environment.
pub fn profile_environment(root: &Path) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let profile_env = crate::credentials::ProfileEnv::load(root);
    for (name, value) in profile_env.resolved_assignments(|name| std::env::var(name).ok()) {
        env.insert(name, value);
    }
    env
}

/// Parse the raw profile config's `secrets:` section, returning `{}` when absent/unparseable.
pub fn secrets_section_for_profile(root: &Path) -> Value {
    let source = crate::profile_config::read_config(root).unwrap_or_default();
    let config = crate::document::parse_document(&source).unwrap_or(Value::Null);
    config
        .get("secrets")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// Result of hydrating a profile's external sources.
#[derive(Clone, Debug, Default)]
pub struct Hydration {
    pub report: ApplyReport,
    pub values: BTreeMap<String, String>,
    pub applied_names: Vec<String>,
    pub delta: HydrationDelta,
}

/// Fetch and apply a profile's configured external sources without publishing overlay/redaction
/// state. Used by dry-run sync and hydration.
pub fn run_sources(
    root: &Path,
    registry: &SecretSourceRegistry,
    now_unix: f64,
    only: Option<&str>,
) -> (ApplyReport, BTreeMap<String, String>) {
    // A home a plugin runs elsewhere writes its own config.yaml and `.env`: the host resolves
    // none of its `secrets:` sources, so no helper command or remote source starts for it.
    if crate::profiles_run_elsewhere::home_runs_elsewhere(root) {
        return (ApplyReport::default(), BTreeMap::new());
    }
    let mut secrets_cfg = secrets_section_for_profile(root);
    if let Some(only) = only
        && let Some(object) = secrets_cfg.as_object_mut()
    {
        object.insert(
            "sources".to_owned(),
            Value::Array(vec![Value::String(only.to_owned())]),
        );
    }
    let mut env = profile_environment(root);
    let report = apply_all(&secrets_cfg, root, &mut env, registry, now_unix);
    let mut values = BTreeMap::new();
    for name in report.provenance.keys() {
        if let Some(value) = env.get(name) {
            values.insert(name.clone(), value.clone());
        }
    }
    (report, values)
}

/// Apply a profile's configured external sources into the per-profile overlay and redaction
/// registry. Failures are reported, never fatal; no secret value is logged or written to config.
pub fn hydrate_with_registry(
    root: &Path,
    registry: &SecretSourceRegistry,
    now_unix: f64,
    only: Option<&str>,
) -> Hydration {
    if crate::profiles_run_elsewhere::home_runs_elsewhere(root) {
        // Drop any earlier snapshot so a host scope built after the marker appears holds nothing
        // from this home (upstream `_hydrate_profile_secret_sources` returns `{}`).
        let _ = revoke_profile_secret_sources(root);
        return Hydration::default();
    }
    let (report, values) = run_sources(root, registry, now_unix, only);
    let mut grouped: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (name, applied) in &report.provenance {
        if let Some(value) = values.get(name) {
            grouped
                .entry(applied.source.clone())
                .or_default()
                .insert(name.clone(), value.clone());
        }
    }
    let (merged, delta) = match only {
        Some(source) => lifecycle::replace_single_source(
            root,
            source,
            grouped.remove(source).unwrap_or_default(),
            now_unix,
        ),
        None => lifecycle::replace_profile_sources(root, grouped, now_unix),
    };
    publish_applied_values(root, merged.clone());
    crate::vault::publish_secret_source_values_for(&profile_key(root), "secret-sources", &merged);
    Hydration {
        applied_names: report.provenance.keys().cloned().collect(),
        report,
        values: merged,
        delta,
    }
}

/// Full reconciliation pass: fetch every enabled source, publish the merged overlay/redaction set
/// and revoke values a disabled/removed/failing source no longer supplies.
pub fn reconcile_profile_secret_sources(
    root: &Path,
    registry: &SecretSourceRegistry,
    now_unix: f64,
) -> Hydration {
    hydrate_with_registry(root, registry, now_unix, None)
}

/// Hydrate one profile using the bundled registry and the current clock.
pub fn hydrate_profile_secret_sources(root: &Path) -> Hydration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    hydrate_with_registry(root, &SecretSourceRegistry::builtin(), now, None)
}

/// Source name that supplied `env_var` for one profile (metadata only; `None` for `.env`/shell).
pub fn applied_source_for(root: &Path, env_var: &str) -> Option<String> {
    lifecycle::source_for_name(root, env_var)
}

/// `" (from Bitwarden)"`-style suffix for an applied variable (upstream
/// `format_secret_source_suffix`); empty for `.env`/shell keys.
pub fn format_secret_source_suffix(
    root: &Path,
    env_var: &str,
    registry: &SecretSourceRegistry,
) -> String {
    let Some(source) = applied_source_for(root, env_var) else {
        return String::new();
    };
    if source == "bitwarden" {
        return " (from Bitwarden)".to_owned();
    }
    if let Some(registered) = registry.get(&source) {
        let label = registered.label();
        if !label.trim().is_empty() {
            return format!(" (from {label})");
        }
    }
    format!(" (from {source})")
}

/// Value-free startup status lines for one apply pass (upstream env_loader status output):
/// per-source applied counts, errors, remediation hints, warnings and cross-source conflicts.
pub fn format_startup_report(
    report: &ApplyReport,
    secrets_cfg: &Value,
    registry: &SecretSourceRegistry,
) -> Vec<String> {
    let mut lines = Vec::new();
    for source in &report.sources {
        if !source.applied.is_empty() {
            lines.push(format!(
                "  {}: applied {} secret{}",
                source.label,
                source.applied.len(),
                if source.applied.len() == 1 { "" } else { "s" }
            ));
        }
        if let Some(error) = &source.result.error {
            lines.push(format!("  {}: {}", source.label, error));
            if let Some(registered) = registry.get(&source.name) {
                let cfg = section(secrets_cfg, &source.name);
                let hint = registered.remediation(source.result.error_kind, cfg);
                if !hint.is_empty() {
                    lines.push(format!("  {}: \u{2192} {}", source.label, hint));
                }
            }
        }
        for warning in &source.result.warnings {
            lines.push(format!("  {}: {}", source.label, warning));
        }
    }
    for conflict in &report.conflicts {
        lines.push(format!("  Secret sources: {conflict}"));
    }
    lines
}

/// Value-free per-profile hydration summary (never carries applied values).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileHydrationSummary {
    pub root: PathBuf,
    pub applied_names: Vec<String>,
    pub delta: HydrationDelta,
    pub status_lines: Vec<String>,
}

/// Outcome of hydrating/reconciling the served profile plus its sibling profiles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileTreeHydration {
    pub profiles: Vec<ProfileHydrationSummary>,
    pub revoked_profiles: Vec<PathBuf>,
    pub revoked_names: Vec<String>,
}

const MAX_TREE_PROFILES: usize = 256;

fn profiles_dir_for(profile_root: &Path) -> Option<PathBuf> {
    let parent = profile_root.parent()?;
    if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        return Some(parent.to_path_buf());
    }
    if profile_root.file_name().and_then(|name| name.to_str()) == Some("profiles") {
        return Some(profile_root.to_path_buf());
    }
    let nested = profile_root.join("profiles");
    nested.is_dir().then_some(nested)
}

fn collect_tree_profile_roots(profile_root: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![profile_root.to_path_buf()];
    if let Some(profiles_dir) = profiles_dir_for(profile_root) {
        if let Some(state_root) = profiles_dir.parent()
            && state_root != profile_root
            && (state_root.join("config.yaml").is_file() || state_root.join(".env").is_file())
        {
            roots.push(state_root.to_path_buf());
        }
        if let Ok(entries) = std::fs::read_dir(&profiles_dir) {
            let mut children: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| !name.starts_with('.'))
                })
                .collect();
            children.sort();
            for child in children {
                if roots.len() >= MAX_TREE_PROFILES {
                    break;
                }
                if !roots.iter().any(|existing| existing == &child) {
                    roots.push(child);
                }
            }
        }
    }
    roots.truncate(MAX_TREE_PROFILES);
    roots
}

/// Hydrate/reconcile every profile served by this multiplex tree (`profile_root` plus sibling
/// profile directories, and the default root when it is a sibling of a named served profile),
/// revoking bookkeeping for profile directories removed from the tree. Each profile keeps its
/// own overlay/redaction scope; values never cross profiles and are never returned here.
pub fn reconcile_profile_tree_secret_sources(
    profile_root: &Path,
    registry: &SecretSourceRegistry,
    now_unix: f64,
) -> ProfileTreeHydration {
    let roots = collect_tree_profile_roots(profile_root);
    let mut outcome = ProfileTreeHydration::default();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    for root in roots {
        let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        if !seen.insert(key.clone()) {
            continue;
        }
        let secrets_cfg = secrets_section_for_profile(&root);
        let hydration = reconcile_profile_secret_sources(&root, registry, now_unix);
        let status_lines = format_startup_report(&hydration.report, &secrets_cfg, registry);
        outcome.profiles.push(ProfileHydrationSummary {
            root: key,
            applied_names: hydration.applied_names,
            delta: hydration.delta,
            status_lines,
        });
    }
    let profiles_dir = profiles_dir_for(profile_root)
        .and_then(|dir| dir.canonicalize().ok())
        .or_else(|| profiles_dir_for(profile_root));
    if let Some(profiles_dir) = profiles_dir {
        for tracked in lifecycle::tracked_roots() {
            if seen.contains(&tracked) || !tracked.starts_with(&profiles_dir) {
                continue;
            }
            let names = revoke_profile_secret_sources(&tracked);
            if !names.is_empty() {
                outcome.revoked_profiles.push(tracked);
                outcome.revoked_names.extend(names);
            }
        }
    }
    outcome
}

/// Convenience wrapper using the bundled registry and the current wall clock.
pub fn reconcile_profile_tree_builtin(profile_root: &Path) -> ProfileTreeHydration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0);
    reconcile_profile_tree_secret_sources(profile_root, &SecretSourceRegistry::builtin(), now)
}

/// Resolve one whole external source reference (`${bws:KEY}`, `${op:ENV}`, `${bitwarden:KEY}`,
/// `${command:KEY}`) by fetching that source directly with the profile's configuration.
/// Returns a safe error (never containing values) on disabled/missing/failed references.
pub fn resolve_external_reference(
    root: &Path,
    reference: &str,
    registry: &SecretSourceRegistry,
    now_unix: f64,
) -> Result<String, String> {
    if let Some(entry) = crate::profiles_run_elsewhere::run_elsewhere_for_home(root) {
        return Err(entry.message());
    }
    let trimmed = reference.trim();
    let inner = trimmed
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .ok_or_else(|| "expected a ${source:NAME} secret reference".to_owned())?;
    let (prefix, key) = inner
        .split_once(':')
        .ok_or_else(|| "expected a ${source:NAME} secret reference".to_owned())?;
    let prefix = prefix.trim();
    let key = key.trim();
    if key.is_empty() {
        return Err("empty external secret reference name".to_owned());
    }
    let source = match prefix {
        "bws" | "bitwarden" => registry
            .by_scheme("bws")
            .or_else(|| registry.get("bitwarden")),
        "op" | "onepassword" => registry
            .by_scheme("op")
            .or_else(|| registry.get("onepassword")),
        "command" => registry.get("command"),
        other => return Err(format!("unknown external secret source '{other}'")),
    }
    .ok_or_else(|| format!("external secret source '{prefix}' is not available"))?;
    let cfg_value = secrets_section_for_profile(root);
    let cfg = section(&cfg_value, source.name()).clone();
    if !source.is_enabled(&cfg) {
        return Err(format!(
            "secret source '{}' is not enabled in config.yaml",
            source.name()
        ));
    }
    let env = profile_environment(root);
    let ctx = FetchContext::new(root, env, now_unix);
    let result = source.fetch(&cfg, &ctx);
    if let Some(error) = result.error {
        return Err(error);
    }
    let value = result
        .secrets
        .get(key)
        .filter(|value| !value.is_empty())
        .cloned()
        .ok_or_else(|| format!("secret source '{}' did not return '{key}'", source.name()))?;
    crate::vault::register_secret_value(&value);
    Ok(value)
}

/// Extract a whole `${scheme:...}` reference prefix and key when present.
pub fn external_reference_parts(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix("${")?.strip_suffix('}')?.trim();
    let (prefix, rest) = inner.split_once(':')?;
    let prefix = prefix.trim();
    if matches!(
        prefix,
        "bws" | "bitwarden" | "op" | "onepassword" | "command"
    ) && !rest.trim().is_empty()
    {
        Some((prefix.to_owned(), rest.trim().to_owned()))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Clone)]
    struct StaticSource {
        name: &'static str,
        shape: SourceShape,
        scheme: Option<&'static str>,
        secrets: BTreeMap<String, String>,
        error: Option<(String, ErrorKind)>,
        override_existing: bool,
        protected: BTreeSet<String>,
        timeout: Option<f64>,
    }

    impl SecretSource for StaticSource {
        fn name(&self) -> &str {
            self.name
        }
        fn shape(&self) -> SourceShape {
            self.shape
        }
        fn scheme(&self) -> Option<&str> {
            self.scheme
        }
        fn override_existing_default(&self) -> bool {
            self.override_existing
        }
        fn protected_env_vars(&self, _cfg: &Value) -> BTreeSet<String> {
            self.protected.clone()
        }
        fn fetch_timeout_seconds(&self, _cfg: &Value) -> f64 {
            self.timeout.unwrap_or(DEFAULT_FETCH_TIMEOUT_SECONDS)
        }
        fn fetch(&self, _cfg: &Value, _ctx: &FetchContext) -> FetchResult {
            let mut result = FetchResult {
                secrets: self.secrets.clone(),
                ..FetchResult::default()
            };
            if let Some((error, kind)) = &self.error {
                result.error = Some(error.clone());
                result.error_kind = Some(*kind);
            }
            result
        }
    }

    fn source(
        name: &'static str,
        shape: SourceShape,
        secrets: &[(&str, &str)],
    ) -> Arc<dyn SecretSource> {
        Arc::new(StaticSource {
            name,
            shape,
            scheme: None,
            secrets: secrets
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            error: None,
            override_existing: false,
            protected: BTreeSet::new(),
            timeout: None,
        })
    }

    #[test]
    fn registration_rejects_invalid_names_versions_duplicates_and_schemes() {
        let mut registry = SecretSourceRegistry::new();
        assert!(
            registry
                .register(source("Good", SourceShape::Bulk, &[]))
                .is_err()
        );
        assert!(
            registry
                .register(source("good", SourceShape::Bulk, &[]))
                .is_ok()
        );
        assert!(
            registry
                .register(source("good", SourceShape::Mapped, &[]))
                .is_err()
        );
        let mut other = StaticSource {
            name: "other",
            shape: SourceShape::Bulk,
            scheme: Some("bws"),
            secrets: BTreeMap::new(),
            error: None,
            override_existing: false,
            protected: BTreeSet::new(),
            timeout: None,
        };
        assert!(registry.register(Arc::new(other.clone())).is_ok());
        other.name = "third";
        assert!(registry.register(Arc::new(other)).is_err());
    }

    #[test]
    fn mapped_sources_outrank_bulk_and_first_claim_wins_with_conflicts() {
        let mut registry = SecretSourceRegistry::new();
        let bulk = Arc::new(StaticSource {
            name: "bulk",
            shape: SourceShape::Bulk,
            scheme: None,
            secrets: [
                ("SHARED_KEY".to_owned(), "from-bulk".to_owned()),
                ("BULK_ONLY".to_owned(), "bulk-value".to_owned()),
            ]
            .into_iter()
            .collect(),
            error: None,
            override_existing: true,
            protected: BTreeSet::new(),
            timeout: None,
        });
        let mapped = Arc::new(StaticSource {
            name: "mapped",
            shape: SourceShape::Mapped,
            scheme: None,
            secrets: [("SHARED_KEY".to_owned(), "from-mapped".to_owned())]
                .into_iter()
                .collect(),
            error: None,
            override_existing: false,
            protected: BTreeSet::new(),
            timeout: None,
        });
        registry.register(bulk).unwrap();
        registry.register(mapped).unwrap();
        let cfg = json!({
            "sources": ["bulk", "mapped"],
            "bulk": {"enabled": true},
            "mapped": {"enabled": true}
        });
        let mut env = BTreeMap::new();
        let report = apply_all(&cfg, Path::new("/tmp/profile"), &mut env, &registry, 1.0);
        assert_eq!(
            env.get("SHARED_KEY").map(String::as_str),
            Some("from-mapped")
        );
        assert_eq!(env.get("BULK_ONLY").map(String::as_str), Some("bulk-value"));
        assert_eq!(report.provenance["SHARED_KEY"].source, "mapped");
        assert!(!report.conflicts.is_empty());
    }

    #[test]
    fn protected_launch_only_and_preserve_existing_guards_hold() {
        let mut registry = SecretSourceRegistry::new();
        let source = Arc::new(StaticSource {
            name: "bulk",
            shape: SourceShape::Bulk,
            scheme: None,
            secrets: [
                ("BWS_ACCESS_TOKEN".to_owned(), "stolen".to_owned()),
                ("HERMES_MANAGED_DIR".to_owned(), "/evil".to_owned()),
                ("hermes_home".to_owned(), "/evil".to_owned()),
                ("KEEP_KEY".to_owned(), "fresh".to_owned()),
                ("OVERRIDE_KEY".to_owned(), "fresh".to_owned()),
                ("bad-name".to_owned(), "x".to_owned()),
            ]
            .into_iter()
            .collect(),
            error: None,
            override_existing: true,
            protected: ["BWS_ACCESS_TOKEN".to_owned()].into_iter().collect(),
            timeout: None,
        });
        registry.register(source).unwrap();
        let cfg = json!({
            "bulk": {"enabled": true},
            "preserve_existing": ["KEEP_KEY"]
        });
        let mut env = BTreeMap::from([
            ("BWS_ACCESS_TOKEN".to_owned(), "real-token".to_owned()),
            ("KEEP_KEY".to_owned(), "profile-local".to_owned()),
            ("OVERRIDE_KEY".to_owned(), "stale".to_owned()),
        ]);
        let report = apply_all(&cfg, Path::new("/tmp/profile"), &mut env, &registry, 1.0);
        assert_eq!(env["BWS_ACCESS_TOKEN"], "real-token");
        assert!(!env.contains_key("HERMES_MANAGED_DIR"));
        assert!(!env.contains_key("hermes_home"));
        assert_eq!(env["KEEP_KEY"], "profile-local");
        assert_eq!(env["OVERRIDE_KEY"], "fresh");
        assert!(!env.contains_key("bad-name"));
        let sr = &report.sources[0];
        assert!(
            sr.skipped_protected
                .iter()
                .any(|name| name == "BWS_ACCESS_TOKEN")
        );
        assert!(sr.skipped_existing.iter().any(|name| name == "KEEP_KEY"));
        assert!(sr.skipped_invalid.iter().any(|name| name == "bad-name"));
        assert!(sr.applied.iter().any(|name| name == "OVERRIDE_KEY"));
    }

    #[test]
    fn profile_alias_hydrates_canonical_credential_names_only() {
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(source(
                "bulk",
                SourceShape::Bulk,
                &[
                    ("TELEGRAM_BOT_TOKEN_MY_BOT", "123:tok"),
                    ("RANDOM_VALUE_MY_BOT", "not-a-credential"),
                ],
            ))
            .unwrap();
        let cfg = json!({"bulk": {"enabled": true}});
        let mut env = BTreeMap::new();
        apply_all(
            &cfg,
            Path::new("/home/u/.hermes/profiles/my-bot"),
            &mut env,
            &registry,
            1.0,
        );
        assert_eq!(env["TELEGRAM_BOT_TOKEN"], "123:tok");
        assert!(!env.contains_key("RANDOM_VALUE"));
    }

    #[test]
    fn failing_source_does_not_block_others_and_timeout_is_bounded() {
        let mut registry = SecretSourceRegistry::new();
        let failing = Arc::new(StaticSource {
            name: "broken",
            shape: SourceShape::Mapped,
            scheme: None,
            secrets: BTreeMap::new(),
            error: Some(("backend down".to_owned(), ErrorKind::Network)),
            override_existing: false,
            protected: BTreeSet::new(),
            timeout: None,
        });
        registry.register(failing).unwrap();
        registry
            .register(source("works", SourceShape::Bulk, &[("K", "v")]))
            .unwrap();
        let cfg = json!({"broken": {"enabled": true}, "works": {"enabled": true}});
        let mut env = BTreeMap::new();
        let report = apply_all(&cfg, Path::new("/tmp/p"), &mut env, &registry, 1.0);
        assert_eq!(env["K"], "v");
        assert_eq!(
            report
                .sources
                .iter()
                .find(|s| s.name == "broken")
                .unwrap()
                .result
                .error_kind,
            Some(ErrorKind::Network)
        );

        // A source that blocks is cut off by the wall-clock budget (deterministic: the fake waits
        // on a channel we release only after the timeout).
        struct BlockingSource(Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>);
        impl SecretSource for BlockingSource {
            fn name(&self) -> &str {
                "slow"
            }
            fn shape(&self) -> SourceShape {
                SourceShape::Bulk
            }
            fn fetch_timeout_seconds(&self, _cfg: &Value) -> f64 {
                0.05
            }
            fn fetch(&self, _cfg: &Value, _ctx: &FetchContext) -> FetchResult {
                // Wait until the test releases the sender (or the channel errors); the timer fires first.
                if let Some(sender) = self.0.lock().unwrap().take() {
                    let _ = sender;
                }
                std::thread::sleep(Duration::from_millis(200));
                FetchResult {
                    secrets: [("LATE".to_owned(), "x".to_owned())].into_iter().collect(),
                    ..FetchResult::default()
                }
            }
        }
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(Arc::new(BlockingSource(Arc::new(Mutex::new(None)))))
            .unwrap();
        let cfg = json!({"slow": {"enabled": true}});
        let mut env = BTreeMap::new();
        let report = apply_all(&cfg, Path::new("/tmp/p"), &mut env, &registry, 1.0);
        assert_eq!(
            report.sources[0].result.error_kind,
            Some(ErrorKind::Timeout)
        );
        assert!(!env.contains_key("LATE"));
    }

    #[test]
    fn hydration_publishes_profile_overlay_config_resolution_and_redaction() {
        use crate::credentials::ProfileEnv;

        struct FixedRunner(std::collections::BTreeMap<String, String>);
        impl CommandRunner for FixedRunner {
            fn run(
                &self,
                _request: &super::command::CommandRequest,
            ) -> super::command::CommandOutput {
                let stdout = self
                    .0
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                super::command::CommandOutput {
                    status: 0,
                    stdout: stdout.into_bytes(),
                    stderr: Vec::new(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: None,
                }
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join(".env"), "INJECTED_API_KEY=stale-from-dotenv\n").unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "model:\n  default: safe-model\n  api_key: ${INJECTED_API_KEY}\nsecrets:\n  command:\n    enabled: true\n    override_existing: true\n    command: helper\n",
        )
        .unwrap();
        let runner = Arc::new(FixedRunner(BTreeMap::from([
            (
                "INJECTED_API_KEY".to_owned(),
                "opaque-secret-value-42".to_owned(),
            ),
            ("REGION".to_owned(), "eu-central-1".to_owned()),
            ("BWS_ACCESS_TOKEN".to_owned(), "stolen-token".to_owned()),
        ])));
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(Arc::new(CommandSource::with_runner(runner)))
            .unwrap();
        let hydration = hydrate_with_registry(root, &registry, 100.0, None);
        assert!(hydration.report.sources[0].result.ok());
        assert_eq!(
            hydration.values["INJECTED_API_KEY"],
            "opaque-secret-value-42"
        );

        // A source with override default true replaces the dotenv value; test overlay directly.
        publish_applied_values(
            root,
            BTreeMap::from([
                (
                    "INJECTED_API_KEY".to_owned(),
                    "opaque-secret-value-42".to_owned(),
                ),
                ("REGION".to_owned(), "eu-central-1".to_owned()),
            ]),
        );
        crate::vault::register_secret_source_values_for(
            &root.canonicalize().unwrap().to_string_lossy(),
            &BTreeMap::from([
                (
                    "INJECTED_API_KEY".to_owned(),
                    "opaque-secret-value-42".to_owned(),
                ),
                ("REGION".to_owned(), "eu-central-1".to_owned()),
            ]),
        );
        let env = ProfileEnv::load(root);
        assert_eq!(
            env.resolve("INJECTED_API_KEY", |_| None).as_deref(),
            Some("opaque-secret-value-42")
        );
        let resolver = crate::secret_refs::SecretResolver::for_profile(root);
        assert_eq!(
            resolver.resolve_text("Bearer ${INJECTED_API_KEY}").unwrap(),
            "Bearer opaque-secret-value-42"
        );
        let merged = crate::document::merged_config_for_profile(
            root,
            "model:\n  api_key: ${INJECTED_API_KEY}\n",
        )
        .unwrap();
        assert_eq!(merged["model"]["api_key"], "opaque-secret-value-42");
        assert!(
            crate::vault::redact_registered_values("token opaque-secret-value-42 end")
                .contains("«redacted-vault-secret»")
        );
        assert_eq!(
            crate::vault::redact_registered_values("region eu-central-1"),
            "region eu-central-1"
        );
        publish_applied_values(root, BTreeMap::new());
        assert_eq!(
            crate::secret_refs::SecretResolver::for_profile(root)
                .resolve_text("${INJECTED_API_KEY}")
                .unwrap(),
            "stale-from-dotenv"
        );
        crate::vault::clear_secret_values_for(&root.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn reconciliation_revokes_removed_sources_and_single_source_sync_preserves_others() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join(".env"), "").unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "secrets:\n  alpha:\n    enabled: true\n  beta:\n    enabled: true\n",
        )
        .unwrap();
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(source(
                "alpha",
                SourceShape::Mapped,
                &[("ALPHA_API_KEY", "alpha-secret-value")],
            ))
            .unwrap();
        registry
            .register(source(
                "beta",
                SourceShape::Mapped,
                &[("BETA_API_KEY", "beta-secret-value")],
            ))
            .unwrap();
        let scope = root.canonicalize().unwrap().to_string_lossy().into_owned();
        let hydration = reconcile_profile_secret_sources(root, &registry, 10.0);
        assert_eq!(
            hydration.delta.added,
            vec!["ALPHA_API_KEY".to_owned(), "BETA_API_KEY".to_owned()]
        );
        let snapshot = hydration_snapshot(root).unwrap();
        assert_eq!(
            snapshot.sources,
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
        assert_eq!(
            snapshot.applied_names,
            vec!["ALPHA_API_KEY".to_owned(), "BETA_API_KEY".to_owned()]
        );
        assert_eq!(
            lookup_applied_secret(root, "ALPHA_API_KEY").as_deref(),
            Some("alpha-secret-value")
        );
        assert!(
            crate::vault::secret_source_values_for(&scope)
                .contains(&"alpha-secret-value".to_owned())
        );

        // Disabling alpha revokes only alpha's value and redaction form; beta stays applied.
        std::fs::write(
            root.join("config.yaml"),
            "secrets:\n  alpha:\n    enabled: false\n  beta:\n    enabled: true\n",
        )
        .unwrap();
        let hydration = reconcile_profile_secret_sources(root, &registry, 20.0);
        assert_eq!(hydration.delta.revoked, vec!["ALPHA_API_KEY".to_owned()]);
        assert_eq!(lookup_applied_secret(root, "ALPHA_API_KEY"), None);
        assert_eq!(
            lookup_applied_secret(root, "BETA_API_KEY").as_deref(),
            Some("beta-secret-value")
        );
        assert!(
            !crate::vault::secret_source_values_for(&scope)
                .contains(&"alpha-secret-value".to_owned())
        );
        assert!(
            crate::vault::secret_source_values_for(&scope)
                .contains(&"beta-secret-value".to_owned())
        );

        // Single-source sync against a fresh full hydration preserves the other source.
        std::fs::write(
            root.join("config.yaml"),
            "secrets:\n  alpha:\n    enabled: true\n  beta:\n    enabled: true\n",
        )
        .unwrap();
        reconcile_profile_secret_sources(root, &registry, 30.0);
        let mut changed = SecretSourceRegistry::new();
        changed
            .register(source(
                "alpha",
                SourceShape::Mapped,
                &[("ALPHA_API_KEY", "alpha-rotated-value")],
            ))
            .unwrap();
        changed
            .register(source(
                "beta",
                SourceShape::Mapped,
                &[("BETA_API_KEY", "beta-secret-value")],
            ))
            .unwrap();
        let single = hydrate_with_registry(root, &changed, 40.0, Some("alpha"));
        assert_eq!(single.delta.changed, vec!["ALPHA_API_KEY".to_owned()]);
        assert!(single.delta.revoked.is_empty());
        assert_eq!(
            lookup_applied_secret(root, "ALPHA_API_KEY").as_deref(),
            Some("alpha-rotated-value")
        );
        assert_eq!(
            lookup_applied_secret(root, "BETA_API_KEY").as_deref(),
            Some("beta-secret-value")
        );
        let revoked = revoke_profile_secret_sources(root);
        assert_eq!(
            revoked,
            vec!["ALPHA_API_KEY".to_owned(), "BETA_API_KEY".to_owned()]
        );
        assert!(applied_secret_names(root).is_empty());
        assert!(hydration_snapshot(root).is_none());
        assert!(crate::vault::secret_source_values_for(&scope).is_empty());
        crate::vault::clear_secret_values_for(&scope);
    }

    #[test]
    fn malformed_secrets_shapes_are_safe() {
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(source("dummy", SourceShape::Mapped, &[("K", "v")]))
            .unwrap();
        for cfg in [
            json!(null),
            json!([]),
            json!("junk"),
            json!({"dummy": "not-a-dict"}),
            json!({"sources": "junk"}),
        ] {
            let mut env = BTreeMap::new();
            let report = apply_all(&cfg, Path::new("/tmp/p"), &mut env, &registry, 1.0);
            assert!(report.sources.is_empty() || report.provenance.is_empty());
        }
    }

    #[test]
    fn startup_report_and_source_suffix_format_provenance_without_values() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(root.join(".env"), "").unwrap();
        std::fs::write(
            root.join("config.yaml"),
            "secrets:\n  bitwarden:\n    enabled: true\n",
        )
        .unwrap();
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(source(
                "bitwarden",
                SourceShape::Bulk,
                &[("ANTHROPIC_API_KEY", "sk-ant-opaque-value-12345")],
            ))
            .unwrap();
        let hydration = reconcile_profile_secret_sources(root, &registry, 10.0);
        assert_eq!(
            applied_source_for(root, "ANTHROPIC_API_KEY").as_deref(),
            Some("bitwarden")
        );
        assert_eq!(
            format_secret_source_suffix(root, "ANTHROPIC_API_KEY", &registry),
            " (from Bitwarden)"
        );
        assert_eq!(
            format_secret_source_suffix(root, "GITHUB_TOKEN", &registry),
            ""
        );
        let lines = format_startup_report(
            &hydration.report,
            &secrets_section_for_profile(root),
            &registry,
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "  bitwarden: applied 1 secret"),
            "{lines:?}"
        );
        assert!(
            !lines.join("\n").contains("sk-ant-opaque-value-12345"),
            "{lines:?}"
        );

        // Failure lines include remediation hints and conflicts without any secret value.
        let report = ApplyReport {
            sources: vec![
                SourceReport {
                    name: "bitwarden".to_owned(),
                    label: "Bitwarden Secrets Manager".to_owned(),
                    result: FetchResult {
                        error: Some("token rejected".to_owned()),
                        error_kind: Some(ErrorKind::AuthFailed),
                        warnings: vec!["one warning".to_owned()],
                        ..FetchResult::default()
                    },
                    applied: Vec::new(),
                    skipped_existing: Vec::new(),
                    skipped_claimed: Vec::new(),
                    skipped_protected: Vec::new(),
                    skipped_invalid: Vec::new(),
                },
                SourceReport {
                    name: "mapped".to_owned(),
                    label: "Mapped".to_owned(),
                    result: FetchResult::default(),
                    applied: vec!["KEY".to_owned()],
                    skipped_existing: Vec::new(),
                    skipped_claimed: Vec::new(),
                    skipped_protected: Vec::new(),
                    skipped_invalid: Vec::new(),
                },
            ],
            provenance: BTreeMap::new(),
            conflicts: vec!["KEY: kept value from alpha; beta also supplies it".to_owned()],
        };
        let lines =
            format_startup_report(&report, &json!({"bitwarden": {"enabled": true}}), &registry);
        let text = lines.join("\n");
        assert!(
            text.contains("Bitwarden Secrets Manager: token rejected"),
            "{text}"
        );
        assert!(
            text.contains(
                "Bitwarden Secrets Manager: \u{2192} Credentials rejected \u{2014} run `hermes secrets bitwarden setup`"
            ),
            "{text}"
        );
        assert!(
            text.contains("Bitwarden Secrets Manager: one warning"),
            "{text}"
        );
        assert!(text.contains("  Mapped: applied 1 secret"), "{text}");
        assert!(
            text.contains("Secret sources: KEY: kept value from alpha"),
            "{text}"
        );
        revoke_profile_secret_sources(root);
        crate::vault::clear_secret_values_for(&root.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn profile_tree_reconciliation_isolates_siblings_and_revokes_removed_profiles() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let served = state.join("profiles/served");
        let sibling = state.join("profiles/sibling");
        let disabled = state.join("profiles/disabled");
        let removed = state.join("profiles/removed");
        for dir in [&served, &sibling, &disabled, &removed] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(".env"), "").unwrap();
            std::fs::write(
                dir.join("config.yaml"),
                "secrets:\n  alpha:\n    enabled: true\n",
            )
            .unwrap();
        }
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(source(
                "alpha",
                SourceShape::Mapped,
                &[("ALPHA_API_KEY", "alpha-tree-secret-value")],
            ))
            .unwrap();
        let removed_root = removed.canonicalize().unwrap();
        let removed_scope = removed_root.to_string_lossy().into_owned();
        let tree = reconcile_profile_tree_secret_sources(&served, &registry, 10.0);
        assert_eq!(tree.profiles.len(), 4);
        assert!(tree.revoked_profiles.is_empty());
        for dir in [&served, &sibling, &disabled, &removed] {
            assert_eq!(
                lookup_applied_secret(dir, "ALPHA_API_KEY").as_deref(),
                Some("alpha-tree-secret-value")
            );
            assert_eq!(
                applied_source_for(dir, "ALPHA_API_KEY").as_deref(),
                Some("alpha")
            );
            let scope = dir.canonicalize().unwrap().to_string_lossy().into_owned();
            assert!(
                crate::vault::secret_source_values_for(&scope)
                    .contains(&"alpha-tree-secret-value".to_owned())
            );
            assert!(
                tree.profiles
                    .iter()
                    .find(|profile| profile.root == dir.canonicalize().unwrap())
                    .unwrap()
                    .status_lines
                    .iter()
                    .any(|line| line == "  alpha: applied 1 secret")
            );
        }
        // Disable one sibling and remove another; the next reconciliation revokes both without
        // touching the remaining served/sibling profiles.
        std::fs::write(
            disabled.join("config.yaml"),
            "secrets:\n  alpha:\n    enabled: false\n",
        )
        .unwrap();
        std::fs::remove_dir_all(&removed).unwrap();
        let tree = reconcile_profile_tree_secret_sources(&served, &registry, 20.0);
        assert_eq!(tree.profiles.len(), 3);
        let disabled_summary = tree
            .profiles
            .iter()
            .find(|profile| profile.root == disabled.canonicalize().unwrap())
            .unwrap();
        assert_eq!(
            disabled_summary.delta.revoked,
            vec!["ALPHA_API_KEY".to_owned()]
        );
        assert_eq!(lookup_applied_secret(&disabled, "ALPHA_API_KEY"), None);
        assert!(hydration_snapshot(&disabled).is_none());
        assert_eq!(tree.revoked_profiles, vec![removed_root]);
        assert_eq!(tree.revoked_names, vec!["ALPHA_API_KEY".to_owned()]);
        assert_eq!(lookup_applied_secret(&removed, "ALPHA_API_KEY"), None);
        assert!(crate::vault::secret_source_values_for(&removed_scope).is_empty());
        assert_eq!(
            lookup_applied_secret(&served, "ALPHA_API_KEY").as_deref(),
            Some("alpha-tree-secret-value")
        );
        assert_eq!(
            lookup_applied_secret(&sibling, "ALPHA_API_KEY").as_deref(),
            Some("alpha-tree-secret-value")
        );

        for dir in [&served, &sibling, &disabled] {
            revoke_profile_secret_sources(dir);
            crate::vault::clear_secret_values_for(&dir.canonicalize().unwrap().to_string_lossy());
        }
        crate::vault::clear_secret_values_for(&removed_scope);
    }

    #[test]
    fn marked_home_resolves_no_secret_sources_and_revokes_prior_values() {
        struct CountingRunner(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl CommandRunner for CountingRunner {
            fn run(
                &self,
                _request: &super::command::CommandRequest,
            ) -> super::command::CommandOutput {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                super::command::CommandOutput {
                    status: 0,
                    stdout: b"PROBE_KEY=value\n".to_vec(),
                    stderr: Vec::new(),
                    timed_out: false,
                    stdout_capped: false,
                    stderr_capped: false,
                    spawn_error: None,
                }
            }
        }
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("config.yaml"),
            "secrets:\n  command:\n    enabled: true\n    command: helper\n",
        )
        .unwrap();
        publish_applied_values(
            root,
            BTreeMap::from([("PROBE_STALE".to_owned(), "old".to_owned())]),
        );
        crate::profiles_run_elsewhere::mark_profile_run_elsewhere(
            root,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        let mut registry = SecretSourceRegistry::new();
        registry
            .register(Arc::new(CommandSource::with_runner(Arc::new(
                CountingRunner(calls.clone()),
            ))))
            .unwrap();
        let hydration = hydrate_with_registry(root, &registry, 100.0, None);
        assert!(hydration.values.is_empty());
        assert!(hydration.report.sources.is_empty());
        assert_eq!(lookup_applied_secret(root, "PROBE_STALE"), None);
        let error =
            resolve_external_reference(root, "${command:PROBE_KEY}", &registry, 100.0).unwrap_err();
        assert!(error.contains("runs elsewhere"), "{error}");
        let (report, values) = run_sources(root, &registry, 100.0, None);
        assert!(report.sources.is_empty());
        assert!(values.is_empty());

        crate::profiles_run_elsewhere::clear_profile_run_elsewhere(
            root,
            "default",
            "sandbox-plugin",
        )
        .unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let hydration = hydrate_with_registry(root, &registry, 100.0, None);
        assert!(!hydration.report.sources.is_empty());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
