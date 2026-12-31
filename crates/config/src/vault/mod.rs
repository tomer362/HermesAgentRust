//! Local encrypted profile vault.
//!
//! Mirrors the profile-scoped credential store of upstream `agent/vault_store.py` at
//! `403e21026342e4fb5856fee10926213e10b9e678` with a bounded, Rust-native crypto slice:
//!
//! * `<profile>/vault/vault.key` is a random 32-byte ChaCha20-Poly1305 key created `0600` in a
//!   `0700` directory. An existing key is never overwritten while ciphertext exists.
//! * `<profile>/vault/vault.json.enc` is an authenticated encrypted JSON envelope (`0600`,
//!   atomic replace). Tampering, key mismatch or a missing key fails closed with a fixed error
//!   that never includes key material, ciphertext or secret values.
//! * `<profile>/vault/vault.lock` is a non-interactive lock marker: while it exists every
//!   read/write/resolve fails closed until `vault unlock` verifies the key and removes it.
//! * `<profile>/vault/.vault.lock` is an advisory lock held across every read-modify-write, so
//!   concurrent processes cannot drop each other's items or mint competing keys.
//! * Secret values are registered in a bounded in-memory exact-value redaction registry so
//!   resolved values cannot be echoed by the text redactor. The registry is never persisted.
//!
//! * Upstream-compatible autofill items (`login`/`payment`/`address`) live in the same encrypted
//!   payload as the generic named secrets, and opt-in OS-keychain storage keeps the key out of the
//!   vault directory behind a `0600` `vault.keyref` pointer.
//! * External password-manager backends, keychain commands and preview fills expose injectable
//!   command/page seams in the sibling modules.
//!
//! The upstream Fernet wire format is intentionally not ported; see
//! `docs/parity/SECRETS_VAULT_PARITY.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::{SecondsFormat, Utc};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::file_lock::FileLock;

pub mod backends;
pub mod exact_stream;
pub mod items;
mod keychain;
pub mod login_controls;
pub mod preview;

pub use backends::{VaultLoginSource, VaultRuntime, VaultSourceStatus};
pub use exact_stream::{ExactValueStreamScrubber, redact_exact_values};
pub use items::{
    ADDRESS_FIELDS, AutofillItem, LOGIN_IDENTIFIER_TYPES, PAYMENT_FIELDS, VAULT_KINDS,
    VaultItemMeta, login_fill_script, normalize_origin, normalize_otp_secret,
    scrub_secret_from_text, totp_now,
};
pub use keychain::{
    CommandKeychain, KEYCHAIN_SERVICE, KEYREF_FILE, KeychainBackend, KeychainHandle,
};
pub use login_controls::{
    ADDRESS_AUTOFILL_TOKENS, ADDRESS_FIELD_TOKENS, ClassifiedLoginControl, Fill,
    INSPECTION_STAMP_ATTR, LOGIN_AUTOFILL_TOKENS, LoginControl, PAYMENT_AUTOFILL_TOKENS,
    PAYMENT_FIELD_TOKENS, build_clear_js, build_fill_js, build_fill_verify_js, build_focus_js,
    build_inspection_js, build_origin_check_js, build_otp_fills, build_unstamp_js,
    classify_checkout_control, classify_login_control, classify_otp_controls, frame_probe_js,
    is_excluded_login_control, parse_inspected_controls, select_checkout_fills,
    select_password_fill,
};
pub use preview::{
    PreviewError, PreviewFillOutcome, PreviewPageBackend, UnavailablePreviewBackend, fill_preview,
};

pub const VAULT_DIR: &str = "vault";
pub const VAULT_KEY_FILE: &str = "vault.key";
pub const VAULT_FILE: &str = "vault.json.enc";
pub const VAULT_LOCK_FILE: &str = "vault.lock";
/// Advisory lock file serializing writers (upstream `.vault.lock`); unrelated to the
/// user-visible [`VAULT_LOCK_FILE`] marker.
const VAULT_WRITE_LOCK_FILE: &str = ".vault.lock";
pub const REDACTED_VAULT_VALUE: &str = "«redacted-vault-secret»";

const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const MAX_VAULT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_KEY_BYTES: u64 = 128;
const MAX_REDACTION_VALUES_PER_SCOPE: usize = 64;
const MIN_REDACTION_VALUE_CHARS: usize = 4;

/// Vault failures are deliberately safe to print: no variant carries a secret value, key bytes
/// or ciphertext.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultError {
    NotInitialized,
    Locked,
    MissingKey,
    InvalidKey,
    DecryptFailed,
    Corrupt(&'static str),
    MissingSecret(String),
    InvalidName,
    InvalidLength,
    InvalidItem(String),
    Keychain(String),
    InvalidKeyRef(String),
    InsufficientRandomness,
    Io(String),
}

impl VaultError {
    pub fn message(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for VaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized => {
                write!(f, "vault is not initialized; run `hermes vault init` first")
            }
            Self::Locked => write!(f, "vault is locked; run `hermes vault unlock` first"),
            Self::MissingKey => write!(
                f,
                "vault key is missing; encrypted vault was left untouched (restore vault.key/vault.keyref or run `hermes vault key` to see where the key is expected)"
            ),
            Self::InvalidKey => write!(
                f,
                "vault key file is invalid; encrypted vault was left untouched"
            ),
            Self::DecryptFailed => {
                write!(
                    f,
                    "vault could not be decrypted (key mismatch or corruption)"
                )
            }
            Self::Corrupt(reason) => write!(f, "vault file is corrupted ({reason})"),
            Self::MissingSecret(name) => write!(f, "vault secret '{name}' is missing"),
            Self::InvalidName => write!(
                f,
                "invalid secret name (use letters, digits, '.', '_', '-' or '/')"
            ),
            Self::InvalidLength => write!(f, "invalid generated secret length"),
            Self::InvalidItem(detail) => write!(f, "{detail}"),
            Self::Keychain(detail) => write!(f, "vault keychain: {detail}"),
            Self::InvalidKeyRef(detail) => write!(f, "{detail}"),
            Self::InsufficientRandomness => write!(f, "secure random source is unavailable"),
            Self::Io(message) => write!(f, "vault storage error: {message}"),
        }
    }
}

impl std::error::Error for VaultError {}

impl From<io::Error> for VaultError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Metadata-only view of a stored secret. Never includes the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultEntryMeta {
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Safe vault diagnostics for `vault status` / `doctor` / `config check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultStatus {
    pub initialized: bool,
    pub locked: bool,
    pub item_count: Option<usize>,
    pub healthy: Option<bool>,
    pub error: Option<String>,
    pub key_present: bool,
    pub key_mode: Option<u32>,
    pub keyref_present: bool,
    pub keyref_mode: Option<u32>,
    pub key_path: PathBuf,
    pub vault_path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VaultItem {
    value: String,
    created_at: String,
    updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VaultPayload {
    version: u32,
    items: BTreeMap<String, VaultItem>,
    #[serde(default)]
    autofill: Vec<AutofillItem>,
}

impl Default for VaultPayload {
    fn default() -> Self {
        Self {
            version: 1,
            items: BTreeMap::new(),
            autofill: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct VaultEnvelope {
    version: u32,
    algorithm: String,
    nonce: String,
    ciphertext: String,
}

/// Location of the local vault key (never the key itself), for `hermes vault key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyLocation {
    pub storage: String,
    pub path: PathBuf,
    pub service: Option<String>,
    pub account: Option<String>,
    pub keychain_entry_left: Option<String>,
}

impl KeyLocation {
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        out.insert("storage".to_owned(), Value::String(self.storage.clone()));
        out.insert(
            "path".to_owned(),
            Value::String(self.path.to_string_lossy().into_owned()),
        );
        if let Some(service) = &self.service {
            out.insert("service".to_owned(), Value::String(service.clone()));
        }
        if let Some(account) = &self.account {
            out.insert("account".to_owned(), Value::String(account.clone()));
        }
        if let Some(left) = &self.keychain_entry_left {
            out.insert(
                "keychain_entry_left".to_owned(),
                Value::String(left.clone()),
            );
        }
        Value::Object(out)
    }
}

/// A profile-scoped encrypted secret store under `<profile>/vault/`.
#[derive(Clone)]
pub struct VaultStore {
    base: PathBuf,
    profile_root: PathBuf,
    keychain: Arc<dyn KeychainBackend>,
    key_storage_override: Option<String>,
}

impl fmt::Debug for VaultStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("VaultStore")
            .field("base", &self.base)
            .field("keychain", &self.keychain.label())
            .finish()
    }
}

impl VaultStore {
    pub fn new(profile_root: &Path) -> Self {
        Self {
            base: profile_root.join(VAULT_DIR),
            profile_root: profile_root.to_path_buf(),
            keychain: Arc::new(CommandKeychain::system()),
            key_storage_override: None,
        }
    }

    /// Test/embedding constructor with an injected keychain backend and key storage mode.
    pub fn with_keychain(
        profile_root: &Path,
        keychain: Arc<dyn KeychainBackend>,
        key_storage: Option<&str>,
    ) -> Self {
        Self {
            base: profile_root.join(VAULT_DIR),
            profile_root: profile_root.to_path_buf(),
            keychain,
            key_storage_override: key_storage.map(str::to_owned),
        }
    }

    pub fn profile_root(&self) -> &Path {
        &self.profile_root
    }

    pub fn keyref_path(&self) -> PathBuf {
        self.base.join(KEYREF_FILE)
    }

    pub fn keychain_label(&self) -> String {
        self.keychain.label()
    }

    /// `vault.key_storage`: `file` (default) or `keychain`, optionally overridden by embedders.
    pub fn configured_key_storage(&self) -> String {
        if let Some(value) = &self.key_storage_override {
            return value.trim().to_ascii_lowercase();
        }
        let raw = crate::profile_config::read_config(&self.profile_root).unwrap_or_default();
        let parsed = crate::document::parse_document(&raw).unwrap_or(Value::Null);
        parsed
            .get("vault")
            .and_then(|vault| vault.get("key_storage"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("file")
            .to_ascii_lowercase()
    }

    /// Where this vault's key lives (never the key itself).
    pub fn key_location(&self) -> KeyLocation {
        let path = self.key_path();
        let keyref = keychain::read_ref(&self.keyref_path()).ok().flatten();
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) {
            return KeyLocation {
                storage: "file".to_owned(),
                path,
                service: None,
                account: None,
                keychain_entry_left: keyref.map(|reference| reference.account),
            };
        }
        match keyref {
            Some(reference) => KeyLocation {
                storage: "keychain".to_owned(),
                path,
                service: Some(reference.service().to_owned()),
                account: Some(reference.account),
                keychain_entry_left: None,
            },
            None => KeyLocation {
                storage: "none".to_owned(),
                path,
                service: None,
                account: None,
                keychain_entry_left: None,
            },
        }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base
    }

    pub fn key_path(&self) -> PathBuf {
        self.base.join(VAULT_KEY_FILE)
    }

    pub fn vault_path(&self) -> PathBuf {
        self.base.join(VAULT_FILE)
    }

    pub fn lock_path(&self) -> PathBuf {
        self.base.join(VAULT_LOCK_FILE)
    }

    fn is_locked(&self) -> bool {
        fs::symlink_metadata(self.lock_path()).is_ok()
    }

    fn ensure_dir(&self) -> Result<(), VaultError> {
        match fs::symlink_metadata(&self.base) {
            Ok(meta) if meta.file_type().is_dir() && !meta.is_symlink() => {}
            Ok(_) => {
                return Err(VaultError::Io(
                    "vault directory is not a regular directory".to_owned(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&self.base)?;
            }
            Err(error) => return Err(error.into()),
        }
        set_mode(&self.base, 0o700);
        Ok(())
    }

    /// Serialize read-modify-write cycles across threads and processes (upstream `_locked`).
    /// Not reentrant: a caller holding the guard must only use the `*_exclusive` helpers.
    fn exclusive(&self) -> Result<FileLock, VaultError> {
        self.ensure_dir()?;
        let path = self.base.join(VAULT_WRITE_LOCK_FILE);
        let guard =
            FileLock::acquire(&path).map_err(|error| VaultError::Io(format!("{error:#}")))?;
        set_mode(&path, 0o600);
        Ok(guard)
    }

    fn require_unlocked(&self) -> Result<(), VaultError> {
        if self.is_locked() {
            return Err(VaultError::Locked);
        }
        Ok(())
    }

    /// Create the vault directory, a fresh `0600` key and an encrypted empty payload. Never
    /// replaces an existing ciphertext or key.
    pub fn init(&self) -> Result<VaultStatus, VaultError> {
        let _guard = self.exclusive()?;
        if self.is_locked() {
            return Err(VaultError::Locked);
        }
        let has_ciphertext = self.has_ciphertext()?;
        let has_key = self.key_path().exists() || self.keyref_path().exists();
        if has_key {
            let key = self.read_key()?;
            if has_ciphertext {
                self.decrypt_payload(&key)?;
            } else {
                self.write_payload_with_key(&key, &VaultPayload::default())?;
            }
            return self.status();
        }
        if has_ciphertext {
            return Err(VaultError::MissingKey);
        }
        let key = self.create_key()?;
        self.write_payload_with_key(&key, &VaultPayload::default())?;
        self.status()
    }

    /// Safe status snapshot. A locked vault is reported as locked without attempting decryption;
    /// an unlocked vault is checked against its key so corruption is visible.
    pub fn status(&self) -> Result<VaultStatus, VaultError> {
        let key_path = self.key_path();
        let vault_path = self.vault_path();
        let key_meta = fs::symlink_metadata(&key_path).ok();
        let key_present = key_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_file());
        let key_mode = key_meta.as_ref().and_then(mode_of);
        let keyref_path = self.keyref_path();
        let keyref_meta = fs::symlink_metadata(&keyref_path).ok();
        let keyref_present = keyref_meta
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_file());
        let keyref_mode = keyref_meta.as_ref().and_then(mode_of);
        let vault_exists = self.has_ciphertext()?;
        let initialized = key_present
            || keyref_present
            || vault_exists
            || fs::symlink_metadata(&self.base).is_ok();
        let locked = self.is_locked();
        let mut status = VaultStatus {
            initialized,
            locked,
            item_count: None,
            healthy: None,
            error: None,
            key_present,
            key_mode,
            keyref_present,
            keyref_mode,
            key_path,
            vault_path,
        };
        if !initialized {
            status.initialized = false;
            return Ok(status);
        }
        if locked {
            return Ok(status);
        }
        match self.read_payload() {
            Ok(payload) => {
                status.item_count = Some(payload.items.len() + payload.autofill.len());
                status.healthy = Some(true);
            }
            Err(error) => {
                status.healthy = Some(false);
                status.error = Some(error.to_string());
            }
        }
        Ok(status)
    }

    /// Create the lock marker. Requires an initialized vault.
    pub fn lock(&self) -> Result<(), VaultError> {
        let status = self.status()?;
        if !status.initialized {
            return Err(VaultError::NotInitialized);
        }
        let _guard = self.exclusive()?;
        atomic_write(&self.lock_path(), b"locked\n", 0o600)?;
        Ok(())
    }

    /// Verify the key can decrypt the vault, then remove the lock marker. Any key/decryption
    /// failure leaves the vault locked.
    pub fn unlock(&self) -> Result<(), VaultError> {
        let status = self.status()?;
        if !status.initialized {
            return Err(VaultError::NotInitialized);
        }
        if !self.key_path().exists() && !self.keyref_path().exists() {
            if self.has_ciphertext()? {
                return Err(VaultError::MissingKey);
            }
            return Err(VaultError::NotInitialized);
        }
        let _guard = self.exclusive()?;
        let key = self.read_key()?;
        if self.has_ciphertext()? {
            self.decrypt_payload(&key)?;
        }
        match fs::remove_file(self.lock_path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Metadata-only listing, sorted by name.
    pub fn list(&self) -> Result<Vec<VaultEntryMeta>, VaultError> {
        let payload = self.read_payload()?;
        Ok(payload
            .items
            .into_iter()
            .map(|(name, item)| VaultEntryMeta {
                name,
                created_at: item.created_at,
                updated_at: item.updated_at,
            })
            .collect())
    }

    /// Names only (never values).
    pub fn names(&self) -> Result<Vec<String>, VaultError> {
        Ok(self.list()?.into_iter().map(|entry| entry.name).collect())
    }

    /// Resolve one secret. The returned value is registered for exact-value redaction.
    pub fn get(&self, name: &str) -> Result<Option<String>, VaultError> {
        validate_name(name)?;
        let payload = self.read_payload()?;
        let value = payload.items.get(name).map(|item| item.value.clone());
        if let Some(value) = &value {
            register_secret_value(value);
        }
        Ok(value)
    }

    /// Require one secret, failing closed when absent.
    pub fn require(&self, name: &str) -> Result<String, VaultError> {
        self.get(name)?
            .ok_or_else(|| VaultError::MissingSecret(name.to_owned()))
    }

    /// Insert or replace a secret. Creates the key/empty vault only when no ciphertext exists;
    /// never mints a new key over existing ciphertext.
    pub fn set(&self, name: &str, value: &str) -> Result<VaultEntryMeta, VaultError> {
        validate_name(name)?;
        let _guard = self.exclusive()?;
        self.set_exclusive(name, value)
    }

    /// [`Self::set`] for a caller already holding [`Self::exclusive`].
    fn set_exclusive(&self, name: &str, value: &str) -> Result<VaultEntryMeta, VaultError> {
        self.require_unlocked()?;
        let mut payload = self.read_payload()?;
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let (created_at, updated_at) = match payload.items.get(name) {
            Some(existing) => (existing.created_at.clone(), now),
            None => (now.clone(), now),
        };
        payload.items.insert(
            name.to_owned(),
            VaultItem {
                value: value.to_owned(),
                created_at: created_at.clone(),
                updated_at: updated_at.clone(),
            },
        );
        let key = self.key_for_write()?;
        self.write_payload_with_key(&key, &payload)?;
        register_secret_value(value);
        Ok(VaultEntryMeta {
            name: name.to_owned(),
            created_at,
            updated_at,
        })
    }

    /// Replace an existing secret. Fails if the name is absent.
    pub fn rotate(&self, name: &str, value: &str) -> Result<VaultEntryMeta, VaultError> {
        validate_name(name)?;
        self.require_unlocked()?;
        if !self.has_ciphertext()? {
            return Err(VaultError::MissingSecret(name.to_owned()));
        }
        let _guard = self.exclusive()?;
        let payload = self.read_payload()?;
        if !payload.items.contains_key(name) {
            return Err(VaultError::MissingSecret(name.to_owned()));
        }
        self.set_exclusive(name, value)
    }

    /// Remove a secret; returns whether it existed.
    pub fn remove(&self, name: &str) -> Result<bool, VaultError> {
        validate_name(name)?;
        let _guard = self.exclusive()?;
        self.require_unlocked()?;
        let mut payload = self.read_payload()?;
        if payload.items.remove(name).is_none() {
            return Ok(false);
        }
        let key = self.key_for_write()?;
        self.write_payload_with_key(&key, &payload)?;
        Ok(true)
    }

    /// Add a validated autofill item (`login`/`payment`/`address`) to the encrypted store.
    pub fn add_item(
        &self,
        kind: &str,
        label: &str,
        secret: &Value,
        origin: Option<&str>,
    ) -> Result<VaultItemMeta, VaultError> {
        let prepared = items::prepare_item(kind, label, origin, secret)?;
        let _guard = self.exclusive()?;
        self.add_prepared_item(None, prepared)
    }

    /// Add an item with an explicit opaque handle. Used by the browser tool compatibility seam
    /// and deterministic tests; new CLI/RPC items use generated `vault_<12 hex>` handles.
    pub fn add_item_with_id(
        &self,
        id: &str,
        kind: &str,
        label: &str,
        secret: &Value,
        origin: Option<&str>,
    ) -> Result<VaultItemMeta, VaultError> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':' | '.'))
        {
            return Err(VaultError::InvalidItem(
                "invalid vault item handle (use letters, digits, '_', '-', ':' or '.')".to_owned(),
            ));
        }
        let prepared = items::prepare_item(kind, label, origin, secret)?;
        let _guard = self.exclusive()?;
        self.add_prepared_item(Some(id), prepared)
    }

    fn add_prepared_item(
        &self,
        explicit_id: Option<&str>,
        prepared: items::PreparedItem,
    ) -> Result<VaultItemMeta, VaultError> {
        self.require_unlocked()?;
        let mut payload = self.read_payload()?;
        let id = match explicit_id {
            Some(id) => id.to_owned(),
            None => self.generate_item_id(&payload)?,
        };
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        let record = AutofillItem {
            id: id.clone(),
            kind: prepared.kind,
            label: prepared.label,
            origin: prepared.origin,
            created_at: now,
            identifier_type: prepared.identifier_type,
            identifier: prepared.identifier,
            allowed_origins: prepared.allowed_origins,
            secret: prepared.secret,
        };
        let meta = record.meta();
        if let Some(existing) = payload.autofill.iter_mut().find(|item| item.id == id) {
            let created_at = existing.created_at.clone();
            *existing = AutofillItem {
                created_at,
                ..record
            };
        } else {
            payload.autofill.push(record);
        }
        let key = self.key_for_write()?;
        self.write_payload_with_key(&key, &payload)?;
        Ok(meta)
    }

    fn generate_item_id(&self, payload: &VaultPayload) -> Result<String, VaultError> {
        for _ in 0..16 {
            let mut random = [0u8; 6];
            SystemRandom::new()
                .fill(&mut random)
                .map_err(|_| VaultError::InsufficientRandomness)?;
            let id = format!("vault_{}", hex::encode(random));
            if !payload.autofill.iter().any(|item| item.id == id) {
                return Ok(id);
            }
        }
        Err(VaultError::InsufficientRandomness)
    }

    /// Metadata-only listing of autofill items (never values).
    pub fn list_items(&self) -> Result<Vec<VaultItemMeta>, VaultError> {
        let payload = self.read_payload()?;
        Ok(payload.autofill.iter().map(AutofillItem::meta).collect())
    }

    pub fn get_meta(&self, id: &str) -> Result<Option<VaultItemMeta>, VaultError> {
        let payload = self.read_payload()?;
        Ok(payload
            .autofill
            .iter()
            .find(|item| item.id == id)
            .map(AutofillItem::meta))
    }

    /// Resolve one autofill item's decrypted secret payload. Server-side use only: callers must
    /// not place the values into results, logs, exceptions or session storage.
    pub fn resolve_secret(&self, id: &str) -> Result<BTreeMap<String, String>, VaultError> {
        let payload = self.read_payload()?;
        let Some(item) = payload.autofill.iter().find(|item| item.id == id) else {
            return Err(VaultError::MissingSecret(id.to_owned()));
        };
        for value in item.secret.values() {
            register_secret_value(value);
            register_secret_value_for(&scope_key(&self.profile_root), value);
        }
        Ok(item.secret.clone())
    }

    /// Remove one autofill item by handle; metadata-only boolean result.
    pub fn remove_item(&self, id: &str) -> Result<bool, VaultError> {
        let _guard = self.exclusive()?;
        self.require_unlocked()?;
        let mut payload = self.read_payload()?;
        let before = payload.autofill.len();
        payload.autofill.retain(|item| item.id != id);
        if payload.autofill.len() == before {
            return Ok(false);
        }
        let key = self.key_for_write()?;
        self.write_payload_with_key(&key, &payload)?;
        Ok(true)
    }

    pub fn has_items(&self) -> bool {
        self.read_payload()
            .map(|payload| !payload.items.is_empty() || !payload.autofill.is_empty())
            .unwrap_or(false)
    }

    /// Repair owner-only permissions on the vault directory, key and ciphertext file.
    pub fn harden_permissions(&self) -> Result<(), VaultError> {
        if fs::symlink_metadata(&self.base).is_ok_and(|meta| meta.is_dir()) {
            set_mode(&self.base, 0o700);
        }
        let key = self.key_path();
        if fs::symlink_metadata(&key).is_ok_and(|meta| meta.file_type().is_file()) {
            set_mode(&key, 0o600);
        }
        let vault = self.vault_path();
        if fs::symlink_metadata(&vault).is_ok_and(|meta| meta.file_type().is_file()) {
            set_mode(&vault, 0o600);
        }
        let keyref = self.keyref_path();
        if fs::symlink_metadata(&keyref).is_ok_and(|meta| meta.file_type().is_file()) {
            set_mode(&keyref, 0o600);
        }
        Ok(())
    }

    fn has_ciphertext(&self) -> Result<bool, VaultError> {
        match fs::symlink_metadata(self.vault_path()) {
            Ok(meta) if meta.file_type().is_file() => Ok(meta.len() > 0),
            Ok(_) => Err(VaultError::Corrupt("vault path is not a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn read_key_file(&self) -> Result<Vec<u8>, VaultError> {
        let path = self.key_path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(VaultError::MissingKey);
            }
            Err(error) => return Err(error.into()),
        };
        if !meta.file_type().is_file() {
            return Err(VaultError::InvalidKey);
        }
        if meta.len() > MAX_KEY_BYTES {
            return Err(VaultError::InvalidKey);
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .and_then(|file| file.take(MAX_KEY_BYTES + 1).read_to_end(&mut bytes))?;
        // Repair loose permissions on an existing key file (upstream chmods 0600 on read).
        set_mode(&path, 0o600);
        if bytes.len() != KEY_LEN {
            return Err(VaultError::InvalidKey);
        }
        Ok(bytes)
    }

    fn decode_key_hex(text: &str) -> Result<Vec<u8>, VaultError> {
        let trimmed = text.trim();
        let key = hex::decode(trimmed).map_err(|_| VaultError::InvalidKey)?;
        if key.len() != KEY_LEN {
            return Err(VaultError::InvalidKey);
        }
        Ok(key)
    }

    /// Adopt a `vault.keyref` copied from another directory (profile clone/rename) under a new
    /// keychain entry owned by `self.base`, never deleting the entry the pointer came from.
    fn adopt_foreign_ref(
        &self,
        reference: &keychain::KeyRef,
        key: &[u8],
    ) -> Option<keychain::KeyRef> {
        if keychain::owns_ref(reference, &self.base) || !self.decrypts(key) {
            return None;
        }
        let mine = keychain::new_ref(&self.base);
        let key_hex = hex::encode(key);
        if self
            .keychain
            .store_key(mine.service(), &mine.account, &key_hex)
            .is_err()
        {
            return None;
        }
        if keychain::write_ref(&self.keyref_path(), &mine).is_ok() {
            return Some(mine);
        }
        // The replace can land before an error; then the saved pointer already names the new
        // entry, which must survive. Otherwise delete the orphan and keep using the shared one.
        if keychain::read_ref(&self.keyref_path())
            .ok()
            .flatten()
            .is_some_and(|current| current.account == mine.account)
        {
            return Some(mine);
        }
        let _ = self.keychain.delete_password(mine.service(), &mine.account);
        None
    }

    /// A `--clone-all` copy carries the source's `vault.keyref`, which names the source's entry;
    /// give the staged clone an entry of its own before publication. Returns the handle to delete
    /// if publication fails, or `None` when no keychain entry was shared.
    pub fn own_copied_key(
        &self,
        published_profile_root: &Path,
    ) -> Result<Option<KeychainHandle>, VaultError> {
        let Some(reference) = keychain::read_ref(&self.keyref_path())? else {
            return Ok(None);
        };
        if self.key_path().exists() {
            return Ok(None);
        }
        let value = match self
            .keychain
            .get_password(reference.service(), &reference.account)
        {
            Ok(Some(value)) => value,
            Ok(None) => return Ok(None),
            Err(error) => {
                return Err(VaultError::Keychain(format!(
                    "its key is in the OS keychain, which this session cannot use ({error}). Clone from a session that can reach the keychain, or run `hermes vault key migrate --to file` on the source first."
                )));
            }
        };
        let Ok(key) = Self::decode_key_hex(&value) else {
            return Ok(None);
        };
        if !self.decrypts(&key) {
            return Ok(None);
        }
        let published_base = published_profile_root.join(VAULT_DIR);
        let mine = keychain::new_ref(&published_base);
        let key_hex = hex::encode(&key);
        if let Err(error) = self
            .keychain
            .store_key(mine.service(), &mine.account, &key_hex)
        {
            return Err(VaultError::Keychain(format!(
                "its key is in the OS keychain, which this session cannot use ({error}). Clone from a session that can reach the keychain, or run `hermes vault key migrate --to file` on the source first."
            )));
        }
        if let Err(error) = keychain::write_ref(&self.keyref_path(), &mine) {
            let _ = self.keychain.delete_password(mine.service(), &mine.account);
            return Err(error);
        }
        Ok(Some(KeychainHandle {
            service: mine.service().to_owned(),
            account: mine.account,
        }))
    }

    /// Delete a keychain entry created by [`Self::own_copied_key`] after a failed publication.
    pub fn discard_keychain_entry(&self, handle: &KeychainHandle) {
        let _ = self
            .keychain
            .delete_password(&handle.service, &handle.account);
    }

    fn read_key(&self) -> Result<Vec<u8>, VaultError> {
        if self.key_path().exists() {
            return self.read_key_file();
        }
        let Some(reference) = keychain::read_ref(&self.keyref_path())? else {
            return Err(VaultError::MissingKey);
        };
        let value = match self
            .keychain
            .get_password(reference.service(), &reference.account)
        {
            Ok(Some(value)) => value,
            Ok(None) => return Err(VaultError::MissingKey),
            Err(error) => {
                return Err(VaultError::Keychain(format!(
                    "the OS keychain is not reachable here ({error}); {} is left untouched — run `hermes vault key`",
                    self.vault_path().display()
                )));
            }
        };
        let key = Self::decode_key_hex(&value)?;
        // A moved profile (rename or legacy clone copy) gets its own keychain entry on first
        // read; the old entry is never deleted because another copy may still depend on it.
        if !keychain::owns_ref(&reference, &self.base) {
            let _ = self.adopt_foreign_ref(&reference, &key);
        }
        Ok(key)
    }

    fn key_for_write(&self) -> Result<Vec<u8>, VaultError> {
        if self.key_path().exists() || self.keyref_path().exists() {
            return self.read_key();
        }
        if self.has_ciphertext()? {
            return Err(VaultError::MissingKey);
        }
        self.create_key()
    }

    fn create_key(&self) -> Result<Vec<u8>, VaultError> {
        self.ensure_dir()?;
        let mut key = vec![0u8; KEY_LEN];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| VaultError::InsufficientRandomness)?;
        if self.configured_key_storage() == "keychain" && self.keychain.is_available() {
            let reference = keychain::new_ref(&self.base);
            let key_hex = hex::encode(&key);
            if self
                .keychain
                .store_key(reference.service(), &reference.account, &key_hex)
                .is_ok()
            {
                if let Err(error) = keychain::write_ref(&self.keyref_path(), &reference) {
                    let _ = self
                        .keychain
                        .delete_password(reference.service(), &reference.account);
                    return Err(error);
                }
                return Ok(key);
            }
        }
        atomic_write(&self.key_path(), &key, 0o600)?;
        Ok(key)
    }

    fn decrypts(&self, key: &[u8]) -> bool {
        if !self.has_ciphertext().unwrap_or(false) {
            return true;
        }
        self.decrypt_payload(key).is_ok()
    }

    fn remove_key_file(&self) {
        match fs::remove_file(self.key_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }

    fn release_ref(&self, reference: &keychain::KeyRef) {
        if keychain::owns_ref(reference, &self.base)
            && !matches!(
                self.keychain
                    .delete_password(reference.service(), &reference.account),
                Ok(true)
            )
        {
            return;
        }
        let _ = fs::remove_file(self.keyref_path());
    }

    /// Move the key between `vault.key` and the OS keychain. The destination is written and
    /// proven to decrypt the vault before the source is removed, so an interrupted move leaves a
    /// working vault and re-running it finishes the job.
    pub fn migrate_key(&self, target: &str) -> Result<String, VaultError> {
        if target != "file" && target != "keychain" {
            return Err(VaultError::InvalidItem(
                "key storage must be 'file' or 'keychain'".to_owned(),
            ));
        }
        let _guard = self.exclusive()?;
        self.require_unlocked()?;
        if target == "keychain" {
            self.migrate_to_keychain()
        } else {
            self.migrate_to_file()
        }
    }

    fn migrate_to_keychain(&self) -> Result<String, VaultError> {
        let existing = keychain::read_ref(&self.keyref_path())?;
        if !self.key_path().exists() {
            if existing.is_some() {
                let key = self.read_key()?;
                if !self.decrypts(&key) {
                    return Err(VaultError::Keychain(format!(
                        "the keychain entry does not open {}; run `hermes vault key`",
                        self.vault_path().display()
                    )));
                }
                return Ok("keychain".to_owned());
            }
            if self.has_ciphertext()? {
                return Err(VaultError::MissingKey);
            }
            if !self.keychain.is_available() {
                return Err(VaultError::Keychain(format!(
                    "no OS keychain is reachable here ({})",
                    self.keychain.label()
                )));
            }
            return Ok("keychain".to_owned());
        }
        let key = self.read_key_file()?;
        if !self.decrypts(&key) {
            return Err(VaultError::Keychain(format!(
                "{} does not decrypt {}, so the key was not moved and nothing was deleted. If the vault's key is in the OS keychain, move this vault.key aside and run `hermes vault key` again.",
                self.key_path().display(),
                self.vault_path().display()
            )));
        }
        let reuse = existing.filter(|reference| keychain::owns_ref(reference, &self.base));
        let created_new = reuse.is_none();
        let reference = reuse.unwrap_or_else(|| keychain::new_ref(&self.base));
        let key_hex = hex::encode(&key);
        if let Err(error) =
            self.keychain
                .store_key(reference.service(), &reference.account, &key_hex)
        {
            if created_new {
                let _ = self
                    .keychain
                    .delete_password(reference.service(), &reference.account);
            }
            return Err(VaultError::Keychain(format!(
                "could not move the vault key to the OS keychain ({error}); it stays in {}",
                self.key_path().display()
            )));
        }
        if created_new && let Err(error) = keychain::write_ref(&self.keyref_path(), &reference) {
            let _ = self
                .keychain
                .delete_password(reference.service(), &reference.account);
            return Err(VaultError::Keychain(format!(
                "could not save {} ({error}); the key stays in {}",
                KEYREF_FILE,
                self.key_path().display()
            )));
        }
        self.remove_key_file();
        Ok("keychain".to_owned())
    }

    fn migrate_to_file(&self) -> Result<String, VaultError> {
        let reference = keychain::read_ref(&self.keyref_path())?;
        if self.key_path().exists() {
            if let Some(reference) = reference {
                let key = self.read_key_file()?;
                if !self.decrypts(&key) {
                    return Err(VaultError::Keychain(format!(
                        "{} does not decrypt {}",
                        self.key_path().display(),
                        self.vault_path().display()
                    )));
                }
                self.release_ref(&reference);
            }
            return Ok("file".to_owned());
        }
        let Some(reference) = reference else {
            if self.has_ciphertext()? {
                return Err(VaultError::MissingKey);
            }
            return Ok("file".to_owned());
        };
        let key = match self
            .keychain
            .get_password(reference.service(), &reference.account)
        {
            Ok(Some(value)) => Self::decode_key_hex(&value)?,
            Ok(None) => {
                return Err(VaultError::Keychain(
                    "the keychain entry does not hold this vault's key; run `hermes vault key`"
                        .to_owned(),
                ));
            }
            Err(error) => {
                return Err(VaultError::Keychain(format!(
                    "cannot read the vault key from the OS keychain: {error}"
                )));
            }
        };
        if !self.decrypts(&key) {
            return Err(VaultError::MissingKey);
        }
        atomic_write(&self.key_path(), &key, 0o600)?;
        let readback =
            fs::read(self.key_path()).map_err(|error| VaultError::Io(error.to_string()))?;
        if readback != key {
            self.remove_key_file();
            return Err(VaultError::Keychain(
                "could not write vault.key; the key stays in the OS keychain".to_owned(),
            ));
        }
        self.release_ref(&reference);
        Ok("file".to_owned())
    }

    fn read_payload(&self) -> Result<VaultPayload, VaultError> {
        self.require_unlocked()?;
        if !self.has_ciphertext()? {
            return Ok(VaultPayload::default());
        }
        let key = self.read_key()?;
        self.decrypt_payload(&key)
    }

    fn decrypt_payload(&self, key: &[u8]) -> Result<VaultPayload, VaultError> {
        let path = self.vault_path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(VaultPayload::default());
            }
            Err(error) => return Err(error.into()),
        };
        if !meta.file_type().is_file() {
            return Err(VaultError::Corrupt("vault path is not a regular file"));
        }
        if meta.len() > MAX_VAULT_BYTES {
            return Err(VaultError::Corrupt("vault file is too large"));
        }
        let text = fs::read_to_string(&path)?;
        let envelope: VaultEnvelope =
            serde_json::from_str(&text).map_err(|_| VaultError::Corrupt("invalid envelope"))?;
        if envelope.version != 1 || envelope.algorithm != "chacha20-poly1305" {
            return Err(VaultError::Corrupt("unsupported envelope"));
        }
        let nonce_bytes = hex::decode(&envelope.nonce)
            .map_err(|_| VaultError::Corrupt("invalid nonce encoding"))?;
        if nonce_bytes.len() != NONCE_LEN {
            return Err(VaultError::Corrupt("invalid nonce length"));
        }
        let mut ciphertext = hex::decode(&envelope.ciphertext)
            .map_err(|_| VaultError::Corrupt("invalid ciphertext encoding"))?;
        let plaintext = open_with_key(key, &nonce_bytes, &mut ciphertext)
            .map_err(|_| VaultError::DecryptFailed)?;
        let payload: VaultPayload =
            serde_json::from_slice(&plaintext).map_err(|_| VaultError::Corrupt("invalid JSON"))?;
        if payload.version != 1 {
            return Err(VaultError::Corrupt("unsupported payload version"));
        }
        Ok(payload)
    }

    fn write_payload_with_key(&self, key: &[u8], payload: &VaultPayload) -> Result<(), VaultError> {
        self.ensure_dir()?;
        self.require_unlocked()?;
        let plaintext = serde_json::to_vec(payload)
            .map_err(|_| VaultError::Corrupt("could not serialize vault"))?;
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| VaultError::InsufficientRandomness)?;
        let ciphertext = seal_with_key(key, &nonce, &plaintext)?;
        let envelope = VaultEnvelope {
            version: 1,
            algorithm: "chacha20-poly1305".to_owned(),
            nonce: hex::encode(nonce),
            ciphertext: hex::encode(ciphertext),
        };
        let text = serde_json::to_vec(&envelope)
            .map_err(|_| VaultError::Corrupt("could not serialize envelope"))?;
        atomic_write(&self.vault_path(), &text, 0o600)?;
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), VaultError> {
    if name.is_empty()
        || name.len() > 256
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/'))
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
    {
        return Err(VaultError::InvalidName);
    }
    Ok(())
}

fn seal_with_key(
    key: &[u8],
    nonce: &[u8; NONCE_LEN],
    plaintext: &[u8],
) -> Result<Vec<u8>, VaultError> {
    let key_bytes: [u8; KEY_LEN] = key.try_into().map_err(|_| VaultError::InvalidKey)?;
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).map_err(|_| VaultError::InvalidKey)?;
    let key = LessSafeKey::new(unbound);
    let mut in_out = plaintext.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(*nonce),
        Aad::empty(),
        &mut in_out,
    )
    .map_err(|_| VaultError::DecryptFailed)?;
    Ok(in_out)
}

fn open_with_key(key: &[u8], nonce: &[u8], ciphertext: &mut [u8]) -> Result<Vec<u8>, VaultError> {
    let key_bytes: [u8; KEY_LEN] = key.try_into().map_err(|_| VaultError::InvalidKey)?;
    let nonce_bytes: [u8; NONCE_LEN] = nonce
        .try_into()
        .map_err(|_| VaultError::Corrupt("invalid nonce length"))?;
    let unbound =
        UnboundKey::new(&CHACHA20_POLY1305, &key_bytes).map_err(|_| VaultError::InvalidKey)?;
    let key = LessSafeKey::new(unbound);
    let plaintext = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::empty(),
            ciphertext,
        )
        .map_err(|_| VaultError::DecryptFailed)?;
    Ok(plaintext.to_vec())
}

fn mode_of(meta: &fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(meta.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

pub(super) fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), VaultError> {
    let parent = path
        .parent()
        .ok_or_else(|| VaultError::Io("vault file has no parent directory".to_owned()))?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    set_mode(file.path(), mode);
    file.persist(path)
        .map_err(|error| VaultError::Io(error.error.to_string()))?;
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    set_mode(path, mode);
    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded exact-value redaction registry (upstream `agent/redact_vault_values.py`
// and `agent/redact_secret_sources.py`).
// ---------------------------------------------------------------------------

static REDACTION_VALUES: LazyLock<Mutex<BTreeMap<String, Vec<String>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Secret-source exact forms keyed by `(profile scope, publisher origin)`. A publish replaces
/// that origin's set, so values a source stops supplying are no longer scrubbed and a failed
/// source cannot leave an unbounded trail of old forms.
type SecretSourceForms = BTreeMap<String, BTreeMap<String, Vec<String>>>;
static SECRET_SOURCE_VALUES: LazyLock<Mutex<SecretSourceForms>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

const SECRET_SOURCES_ORIGIN: &str = "secret-sources";

fn scope_key(root: &Path) -> String {
    root.canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn redaction_scope() -> String {
    crate::credentials::active_root()
        .map(|path| scope_key(&path))
        .unwrap_or_else(|| "default".to_owned())
}

/// Register one exact secret value for the active profile scope. Values shorter than four
/// characters are ignored to avoid rewriting ordinary output.
pub fn register_secret_value(value: &str) {
    register_secret_value_for(&redaction_scope(), value);
}

pub fn register_secret_value_for(scope: &str, value: &str) {
    if value.chars().count() < MIN_REDACTION_VALUE_CHARS {
        return;
    }
    let mut forms = vec![value.to_owned()];
    let normalized = value.replace(['\r', '\n'], "");
    if normalized != value && normalized.chars().count() >= MIN_REDACTION_VALUE_CHARS {
        forms.push(normalized);
    }
    if let Ok(json) = serde_json::to_string(value) {
        let escaped = json.trim_matches('"').to_owned();
        if escaped != value && escaped.chars().count() >= MIN_REDACTION_VALUE_CHARS {
            forms.push(escaped);
        }
    }
    let Ok(mut registry) = REDACTION_VALUES.lock() else {
        return;
    };
    let bucket = registry.entry(scope.to_owned()).or_default();
    for form in forms {
        bucket.retain(|existing| existing != &form);
        bucket.push(form);
    }
    trim_bucket(bucket);
}

pub fn clear_secret_values_for(scope: &str) {
    if let Ok(mut registry) = REDACTION_VALUES.lock() {
        registry.remove(scope);
    }
    if let Ok(mut registry) = SECRET_SOURCE_VALUES.lock() {
        registry.remove(scope);
    }
}

fn trim_bucket(bucket: &mut Vec<String>) {
    while bucket.len() > MAX_REDACTION_VALUES_PER_SCOPE {
        bucket.remove(0);
    }
}

fn secret_source_password_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("passwd") || lower.contains("password") {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    words
        .iter()
        .any(|word| matches!(*word, "pass" | "pw" | "pwd"))
        || lower.ends_with("_PWD")
        || lower == "SSHPASS"
}

fn secret_source_strong_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if secret_source_password_name(name) {
        return true;
    }
    let words: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words
        .iter()
        .any(|word| matches!(*word, "token" | "secret" | "credential" | "auth" | "bearer"))
    {
        return true;
    }
    words.windows(2).any(|pair| {
        matches!(
            pair[0],
            "api" | "auth" | "access" | "refresh" | "session" | "id" | "bearer" | "private"
        ) && matches!(pair[1], "key" | "token")
    })
}

fn plain_word_or_hostname(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic()
        && chars.clone().all(|ch| ch.is_ascii_lowercase())
        && !value.contains(['-', '.'])
    {
        return true;
    }
    if value.contains('.')
        && value
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '.'))
        && value
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    {
        return true;
    }
    false
}

fn credential_shaped(value: &str) -> bool {
    if value.contains("PRIVATE KEY") || value.contains("://") && value.contains('@') {
        return true;
    }
    const PREFIXES: [&str; 12] = [
        "sk-",
        "sk_",
        "ghp_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "ASIA",
        "AIza",
        "glpat-",
        "whsec_",
        "eyJ",
    ];
    if PREFIXES.iter().any(|prefix| value.starts_with(prefix)) {
        return true;
    }
    let len = value.chars().count();
    if len >= 16 && value.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return true;
    }
    if len >= 20
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "_./+=-".contains(ch))
    {
        return true;
    }
    len >= 12
        && value.chars().any(|ch| ch.is_ascii_lowercase())
        && value.chars().any(|ch| ch.is_ascii_uppercase())
        && value.chars().any(|ch| ch.is_ascii_digit())
}

fn worth_registering_secret_source(name: &str, value: &str) -> bool {
    let stripped = value.trim();
    if stripped.chars().count() < 8 {
        return false;
    }
    if stripped.contains('\n') || stripped.contains('\r') || credential_shaped(stripped) {
        return true;
    }
    if secret_source_password_name(name) {
        return true;
    }
    secret_source_strong_name(name) && !plain_word_or_hostname(stripped)
}

fn json_text_value(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            if text.contains("-----BEGIN ") {
                out.push(text.clone());
                if text.contains("\\n") {
                    out.push(text.replace("\\r\\n", "\n").replace("\\n", "\n"));
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                json_text_value(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                json_text_value(item, out);
            }
        }
        _ => {}
    }
}

/// Every PEM-bearing text in *value*: itself and each string inside it when it is JSON (a
/// service-account `private_key` carries its key as `\\n`-escaped text).
fn pem_texts(value: &str) -> Vec<String> {
    let mut texts = Vec::new();
    if !value.contains("-----BEGIN ") {
        return texts;
    }
    texts.push(value.to_owned());
    if value.contains("\\n") {
        match serde_json::from_str::<Value>(value) {
            Ok(parsed) => json_text_value(&parsed, &mut texts),
            Err(_) => {
                texts.push(value.replace("\\r\\n", "\n").replace("\\n", "\n"));
            }
        }
    }
    texts
}

/// Line-oriented output (`env | sort`, `sed -n 2,4p` of a key file) splits a PEM body from its
/// armor and from the rest of the value. The joined form and bare base64 body lines are
/// registered as exact forms.
fn multiline_fragments(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    if value.contains('\n') || value.contains('\r') {
        let joined = value.replace(['\r', '\n'], "");
        if joined.chars().count() >= 16 {
            out.push(joined);
        }
        for line in value.lines() {
            let trimmed = line.trim();
            if trimmed.len() >= 16
                && trimmed
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    for text in pem_texts(value) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.len() >= 16
                && trimmed
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '='))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn secret_source_forms(name: &str, value: &str) -> Vec<String> {
    if !worth_registering_secret_source(name, value) {
        return Vec::new();
    }
    let stripped = value.trim();
    let mut forms = Vec::new();
    let mut push = |form: &str| {
        if form.chars().count() >= MIN_REDACTION_VALUE_CHARS && !forms.contains(&form.to_owned()) {
            forms.push(form.to_owned());
        }
    };
    push(value);
    if stripped != value {
        push(stripped);
    }
    for form in [value, stripped] {
        if let Ok(json) = serde_json::to_string(form) {
            let escaped = json.trim_matches('"');
            if escaped != form {
                push(escaped);
            }
        }
    }
    for fragment in multiline_fragments(value) {
        push(&fragment);
    }
    forms
}

/// Replace one origin's exact forms for a profile scope. An empty map unregisters that origin
/// (revocation or disabled source). Only values classified as credentials (or under a
/// secret-named variable) register; mundane bulk settings are never global substring scrubs.
pub fn publish_secret_source_values_for(
    scope: &str,
    origin: &str,
    values: &BTreeMap<String, String>,
) {
    let mut forms = Vec::new();
    for (name, value) in values {
        for form in secret_source_forms(name, value) {
            if !forms.contains(&form) {
                forms.push(form);
            }
        }
    }
    if forms.len() > MAX_REDACTION_VALUES_PER_SCOPE {
        let start = forms.len() - MAX_REDACTION_VALUES_PER_SCOPE;
        forms.drain(..start);
    }
    let Ok(mut registry) = SECRET_SOURCE_VALUES.lock() else {
        return;
    };
    if forms.is_empty() {
        if let Some(origins) = registry.get_mut(scope) {
            origins.remove(origin);
            if origins.is_empty() {
                registry.remove(scope);
            }
        }
    } else {
        registry
            .entry(scope.to_owned())
            .or_default()
            .insert(origin.to_owned(), forms);
    }
}

/// Register values applied from an external secret source for exact-value redaction. Only values
/// that look like credentials (or live under secret-named variables) are registered, and every
/// registered form stays inside the bounded per-scope bucket. Never persisted or logged.
pub fn register_secret_source_values_for(scope: &str, values: &BTreeMap<String, String>) {
    publish_secret_source_values_for(scope, SECRET_SOURCES_ORIGIN, values);
}

pub fn register_secret_source_value_for(scope: &str, name: &str, value: &str) {
    let forms = secret_source_forms(name, value);
    if forms.is_empty() {
        return;
    }
    let Ok(mut registry) = SECRET_SOURCE_VALUES.lock() else {
        return;
    };
    let bucket = registry
        .entry(scope.to_owned())
        .or_default()
        .entry(SECRET_SOURCES_ORIGIN.to_owned())
        .or_default();
    for form in forms {
        bucket.retain(|existing| existing != &form);
        bucket.push(form);
    }
    trim_bucket(bucket);
}

/// Every exact secret-source form registered for one profile scope, longest first.
pub fn secret_source_values_for(scope: &str) -> Vec<String> {
    let Ok(registry) = SECRET_SOURCE_VALUES.lock() else {
        return Vec::new();
    };
    let mut values: Vec<String> = registry
        .get(scope)
        .into_iter()
        .flat_map(|origins| origins.values().flatten().cloned())
        .collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    values
}

pub fn clear_secret_values() {
    clear_secret_values_for(&redaction_scope());
}

pub fn clear_all_secret_values() {
    if let Ok(mut registry) = REDACTION_VALUES.lock() {
        registry.clear();
    }
    if let Ok(mut registry) = SECRET_SOURCE_VALUES.lock() {
        registry.clear();
    }
}

fn scoped_values(scope: &str) -> Vec<String> {
    let mut values = Vec::new();
    if let Ok(registry) = REDACTION_VALUES.lock()
        && let Some(bucket) = registry.get(scope)
    {
        values.extend(bucket.iter().cloned());
    }
    values.extend(secret_source_values_for(scope));
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    values
}

fn all_registered_values() -> Vec<String> {
    let mut values = Vec::new();
    if let Ok(registry) = REDACTION_VALUES.lock() {
        values.extend(registry.values().flatten().cloned());
    }
    if let Ok(registry) = SECRET_SOURCE_VALUES.lock() {
        values.extend(
            registry
                .values()
                .flat_map(|origins| origins.values().flatten().cloned()),
        );
    }
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    values.dedup();
    values
}

fn replace_values(mut text: String, values: &[String]) -> String {
    for value in values {
        if !value.is_empty() && text.contains(value.as_str()) {
            text = text.replace(value.as_str(), REDACTED_VAULT_VALUE);
        }
    }
    text
}

/// Replace every registered exact vault value, longest first.
pub fn redact_registered_values(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let values = all_registered_values();
    replace_values(text.to_owned(), &values)
}

/// Replace exact values registered for one profile scope only (multiplex profile isolation).
pub fn redact_registered_values_for(scope: &str, text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let values = scoped_values(scope);
    replace_values(text.to_owned(), &values)
}

fn active_redaction_scope() -> Option<String> {
    crate::credentials::active_root().map(|path| scope_key(&path))
}

/// Scrub the active profile's exact values. When no profile is activated (unit tests and
/// standalone library users), fall back to the legacy union registry.
pub fn redact_registered_values_for_active(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    match active_redaction_scope() {
        Some(scope) => redact_registered_values_for(&scope, text),
        None => redact_registered_values(text),
    }
}

/// Generate `bytes` cryptographically random bytes as lowercase hex (secure random source).
pub fn generate_secret(bytes: usize) -> Result<String, VaultError> {
    if bytes == 0 || bytes > 4096 {
        return Err(VaultError::InvalidLength);
    }
    let mut buffer = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| VaultError::InsufficientRandomness)?;
    Ok(hex::encode(buffer))
}

/// Resolve a single whole-value `${vault:NAME}` / `${secret:NAME}` reference without involving
/// the active profile (used by the secrets CLI to resolve explicit references).
pub fn vault_reference_name(text: &str) -> Option<Result<String, VaultError>> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix("${")?.strip_suffix('}')?.trim();
    for prefix in ["vault:", "secret:"] {
        if let Some(name) = inner.strip_prefix(prefix) {
            let name = name.trim();
            if name.is_empty() {
                return Some(Err(VaultError::InvalidName));
            }
            return Some(validate_name(name).map(|()| name.to_owned()));
        }
    }
    None
}

/// List vault references embedded in a JSON config value as `(path, reference)` pairs, without
/// resolving them or touching secret values.
pub fn embedded_vault_references(value: &Value) -> Vec<(String, String)> {
    fn walk(value: &Value, path: &str, out: &mut Vec<(String, String)>) {
        match value {
            Value::String(text) => {
                let mut rest = text.as_str();
                while let Some(start) = rest.find("${") {
                    let after = &rest[start + 2..];
                    let Some(end) = after.find('}') else {
                        break;
                    };
                    let raw = &rest[start..start + 2 + end + 1];
                    let inner = after[..end].trim();
                    if inner.starts_with("vault:") || inner.starts_with("secret:") {
                        out.push((path.to_owned(), raw.to_owned()));
                    }
                    rest = &after[end + 1..];
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    walk(item, &format!("{path}[{index}]"), out);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    let next = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(item, &next, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    static VAULT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_guard() -> std::sync::MutexGuard<'static, ()> {
        VAULT_TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[test]
    fn init_creates_owner_only_key_and_empty_vault() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        let status = store.init().unwrap();
        assert!(status.initialized);
        assert!(!status.locked);
        assert_eq!(status.item_count, Some(0));
        assert!(status.key_present);
        assert_eq!(status.key_path, temp.path().join("vault/vault.key"));
        assert!(store.vault_path().is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.key_path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(store.vault_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(store.base_dir()).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        // Ciphertext never contains the plaintext secret or key bytes.
        let key = fs::read(store.key_path()).unwrap();
        assert_eq!(key.len(), KEY_LEN);
        store
            .set("OPENAI_API_KEY", "sk-vault-secret-value-123456")
            .unwrap();
        let blob = fs::read_to_string(store.vault_path()).unwrap();
        assert!(!blob.contains("sk-vault-secret-value-123456"));
        assert!(!blob.contains(&hex::encode(&key)));
        assert_eq!(
            store.require("OPENAI_API_KEY").unwrap(),
            "sk-vault-secret-value-123456"
        );
    }

    #[test]
    fn set_list_rotate_remove_and_metadata_never_contain_values() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        store.set("api/token", "first-secret-value").unwrap();
        store.set("db_password", "db-secret-value").unwrap();
        let names = store.names().unwrap();
        assert_eq!(names, vec!["api/token", "db_password"]);
        let list = store.list().unwrap();
        let rendered = format!("{list:?}");
        assert!(!rendered.contains("first-secret-value"));
        assert!(!rendered.contains("db-secret-value"));
        assert!(!store.list().unwrap().is_empty());
        store.rotate("api/token", "rotated-secret-value").unwrap();
        assert_eq!(store.require("api/token").unwrap(), "rotated-secret-value");
        assert!(store.rotate("missing", "x").is_err());
        assert!(store.remove("api/token").unwrap());
        assert!(!store.remove("api/token").unwrap());
        assert!(matches!(
            store.require("api/token"),
            Err(VaultError::MissingSecret(_))
        ));
    }

    #[test]
    fn lock_blocks_reads_and_unlock_verifies_key() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        store.init().unwrap();
        store.set("token", "secret-value-for-lock").unwrap();
        store.lock().unwrap();
        assert!(store.lock_path().is_file());
        assert!(matches!(store.get("token"), Err(VaultError::Locked)));
        assert!(matches!(store.list(), Err(VaultError::Locked)));
        assert!(matches!(store.set("x", "y"), Err(VaultError::Locked)));
        assert!(store.status().unwrap().locked);
        assert_eq!(store.status().unwrap().item_count, None);
        store.unlock().unwrap();
        assert_eq!(store.require("token").unwrap(), "secret-value-for-lock");
    }

    #[test]
    fn tampered_ciphertext_or_missing_key_fails_closed_without_leaking() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        store.set("token", "super-secret-token-value").unwrap();
        let original = fs::read_to_string(store.vault_path()).unwrap();
        // Flip one hex nibble of ciphertext.
        let mut envelope: VaultEnvelope = serde_json::from_str(&original).unwrap();
        let mut cipher = hex::decode(&envelope.ciphertext).unwrap();
        cipher[0] ^= 0xff;
        envelope.ciphertext = hex::encode(cipher);
        fs::write(store.vault_path(), serde_json::to_vec(&envelope).unwrap()).unwrap();
        let error = store.require("token").unwrap_err();
        assert!(matches!(error, VaultError::DecryptFailed));
        let rendered = error.to_string();
        assert!(!rendered.contains("super-secret-token-value"));
        assert!(rendered.contains("could not be decrypted"));
        // Lock marker stays if unlock cannot decrypt.
        store.lock().unwrap();
        assert!(store.unlock().is_err());
        assert!(store.lock_path().is_file());

        let temp2 = tempfile::tempdir().unwrap();
        let store2 = VaultStore::new(temp2.path());
        store2.set("token", "another-secret-value").unwrap();
        fs::remove_file(store2.key_path()).unwrap();
        assert!(matches!(
            store2.require("token"),
            Err(VaultError::MissingKey)
        ));
        // Setting a new value must not mint a replacement key over existing ciphertext.
        let error = store2.set("other", "value").unwrap_err();
        assert!(matches!(error, VaultError::MissingKey));
        assert!(!store2.key_path().exists());
    }

    #[test]
    fn concurrent_first_writers_share_one_key_and_keep_every_item() {
        let _guard = test_guard();
        const WRITERS: usize = 8;
        const ITEMS: usize = 5;
        let temp = tempfile::tempdir().unwrap();
        let barrier = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let barrier = &barrier;
                let root = temp.path();
                scope.spawn(move || {
                    let store = VaultStore::new(root);
                    barrier.wait();
                    for item in 0..ITEMS {
                        store
                            .set(&format!("w{writer}/i{item}"), "concurrent-secret-value")
                            .unwrap();
                    }
                });
            }
        });
        assert_eq!(
            VaultStore::new(temp.path()).names().unwrap().len(),
            WRITERS * ITEMS
        );
    }

    #[test]
    fn deterministic_nonce_roundtrip_and_tamper_detection() {
        let _guard = test_guard();
        let key = [7u8; KEY_LEN];
        let nonce = [9u8; NONCE_LEN];
        let plaintext = br#"{"version":1,"items":{}}"#;
        let sealed = seal_with_key(&key, &nonce, plaintext).unwrap();
        let mut sealed_copy = sealed.clone();
        let opened = open_with_key(&key, &nonce, &mut sealed_copy).unwrap();
        assert_eq!(opened, plaintext);
        let mut tampered = sealed;
        tampered[0] ^= 1;
        assert!(open_with_key(&key, &nonce, &mut tampered).is_err());
        let mut wrong_nonce = nonce;
        wrong_nonce[0] ^= 1;
        let mut sealed_again = seal_with_key(&key, &nonce, plaintext).unwrap();
        assert!(open_with_key(&key, &wrong_nonce, &mut sealed_again).is_err());
    }

    #[test]
    fn redaction_registry_scrubs_exact_values_and_respects_scope_bounds() {
        let _guard = test_guard();
        clear_all_secret_values();
        register_secret_value_for("scope-a", "opaque-vault-value-42");
        let out = redact_registered_values("prefix opaque-vault-value-42 suffix");
        assert_eq!(out, "prefix «redacted-vault-secret» suffix");
        assert_eq!(redact_registered_values("ordinary text"), "ordinary text");
        clear_secret_values_for("scope-a");
        assert_eq!(
            redact_registered_values("prefix opaque-vault-value-42 suffix"),
            "prefix opaque-vault-value-42 suffix"
        );
    }

    #[test]
    fn scoped_registry_isolates_profiles_and_replaces_origins() {
        let _guard = test_guard();
        clear_all_secret_values();
        let a = "profile-a-secret-value-1234";
        let b = "profile-b-secret-value-5678";
        register_secret_value_for("scope-a", a);
        register_secret_value_for("scope-b", b);
        assert_eq!(
            redact_registered_values_for("scope-a", &format!("x {a} y {b}")),
            format!("x «redacted-vault-secret» y {b}")
        );
        assert_eq!(
            redact_registered_values_for("scope-b", &format!("x {a} y {b}")),
            format!("x {a} y «redacted-vault-secret»")
        );
        clear_secret_values_for("scope-a");
        assert!(redact_registered_values_for("scope-b", b).contains("«redacted-vault-secret»"));
        assert!(!redact_registered_values_for("scope-a", a).contains("«redacted"));

        let first = BTreeMap::from([("VENDOR_TOKEN".to_owned(), a.to_owned())]);
        let second = BTreeMap::from([("OTHER_SECRET".to_owned(), b.to_owned())]);
        publish_secret_source_values_for("scope-src", "origin", &first);
        assert!(redact_registered_values_for("scope-src", a).contains("«redacted"));
        publish_secret_source_values_for("scope-src", "origin", &second);
        assert_eq!(redact_registered_values_for("scope-src", a), a);
        assert!(redact_registered_values_for("scope-src", b).contains("«redacted"));
        publish_secret_source_values_for("scope-src", "origin", &BTreeMap::new());
        assert_eq!(redact_registered_values_for("scope-src", b), b);
        clear_all_secret_values();
    }

    #[test]
    fn secret_source_registry_splits_json_embedded_pem_body_lines() {
        let _guard = test_guard();
        clear_all_secret_values();
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
        let value = serde_json::json!({
            "type": "service_account",
            "private_key": format!("-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\n")
        })
        .to_string();
        let values = BTreeMap::from([("GOOGLE_CREDENTIALS".to_owned(), value)]);
        publish_secret_source_values_for("scope-pem", "secret-sources", &values);
        let redacted = redact_registered_values_for("scope-pem", &format!("line {body} end"));
        assert!(!redacted.contains(body), "{redacted}");
        clear_all_secret_values();
    }

    struct MemoryKeychain {
        entries: Mutex<BTreeMap<(String, String), String>>,
        fails_store: std::sync::atomic::AtomicBool,
    }

    impl MemoryKeychain {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                entries: Mutex::new(BTreeMap::new()),
                fails_store: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    impl KeychainBackend for MemoryKeychain {
        fn label(&self) -> String {
            "in-memory keychain".to_owned()
        }

        fn get_password(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&(service.to_owned(), account.to_owned()))
                .cloned())
        }

        fn set_password(&self, service: &str, account: &str, password: &str) -> Result<(), String> {
            if self.fails_store.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("keychain unavailable".to_owned());
            }
            self.entries.lock().unwrap().insert(
                (service.to_owned(), account.to_owned()),
                password.to_owned(),
            );
            Ok(())
        }

        fn delete_password(&self, service: &str, account: &str) -> Result<bool, String> {
            self.entries
                .lock()
                .unwrap()
                .remove(&(service.to_owned(), account.to_owned()));
            Ok(true)
        }
    }

    #[test]
    fn autofill_items_are_encrypted_metadata_is_password_free_and_can_be_removed() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let store = VaultStore::new(temp.path());
        let secret = serde_json::json!({
            "identifier_type": "email",
            "identifier": "me@example.com",
            "password": "s3cret-pw-9000",
            "otp_secret": "JBSWY3DPEHPK3PXP",
        });
        let meta = store
            .add_item(
                "login",
                "Example login",
                &secret,
                Some("https://example.com"),
            )
            .unwrap();
        assert!(meta.id.starts_with("vault_"));
        assert_eq!(meta.id.len(), "vault_".len() + 12);
        assert_eq!(meta.origin.as_deref(), Some("https://example.com"));
        assert_eq!(meta.identifier.as_deref(), Some("me@example.com"));
        assert_eq!(meta.identifier_type.as_deref(), Some("email"));
        assert!(meta.has_otp);
        let listed = store.list_items().unwrap();
        assert_eq!(listed.len(), 1);
        let rendered = serde_json::to_string(&listed[0].to_json()).unwrap();
        assert!(!rendered.contains("s3cret-pw-9000"));
        assert!(!rendered.contains("JBSWY3DPEHPK3PXP"));
        assert!(!rendered.contains("password"));
        let blob = fs::read_to_string(store.vault_path()).unwrap();
        assert!(!blob.contains("s3cret-pw-9000"));
        let resolved = store.resolve_secret(&meta.id).unwrap();
        assert_eq!(resolved["password"], "s3cret-pw-9000");
        assert_eq!(
            store.require("absent").unwrap_err().to_string(),
            "vault secret 'absent' is missing"
        );
        assert!(
            matches!(store.resolve_secret(&meta.id), Ok(map) if map.contains_key("otp_secret"))
        );
        assert_eq!(store.status().unwrap().item_count, Some(1));
        assert!(store.remove_item(&meta.id).unwrap());
        assert!(!store.remove_item(&meta.id).unwrap());
        assert!(store.list_items().unwrap().is_empty());

        // Validation errors never carry the secret value.
        let error = store
            .add_item(
                "login",
                "No origin",
                &serde_json::json!({"identifier_type": "email", "identifier": "u@x", "password": "s3cret-pw-9000"}),
                None,
            )
            .unwrap_err();
        assert!(!error.to_string().contains("s3cret-pw-9000"));
        let payment = store
            .add_item(
                "payment",
                "Card",
                &serde_json::json!({"card_number": "4111111111111111", "exp_month": "12", "exp_year": "2030", "cvc": "123"}),
                None,
            )
            .unwrap();
        assert_eq!(payment.kind, "payment");
    }

    #[test]
    fn keychain_mode_stores_key_outside_vault_and_migrates_both_ways() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let keychain = MemoryKeychain::new();
        let store = VaultStore::with_keychain(temp.path(), keychain.clone(), Some("keychain"));
        let secret = serde_json::json!({"identifier_type": "email", "identifier": "u@example.com", "password": "keychain-pw"});
        let item = store
            .add_item("login", "Example", &secret, Some("https://example.com"))
            .unwrap();
        assert!(!store.key_path().exists());
        assert!(store.vault_path().is_file());
        assert!(store.keyref_path().is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.keyref_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(keychain.entries.lock().unwrap().len(), 1);
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );
        let location = store.key_location();
        assert_eq!(location.storage, "keychain");
        assert!(location.account.is_some());
        let pointer = fs::read_to_string(store.keyref_path()).unwrap();
        assert!(!pointer.contains("keychain-pw"));
        assert!(!pointer.contains(&hex::encode(fs::read(store.vault_path()).unwrap())));

        // Migration to file writes 0600 key after verification and removes the pointer/entry.
        assert_eq!(store.migrate_key("file").unwrap(), "file");
        assert!(store.key_path().is_file());
        assert!(!store.keyref_path().exists());
        assert!(keychain.entries.lock().unwrap().is_empty());
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(store.key_path()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // And back to the keychain.
        assert_eq!(store.migrate_key("keychain").unwrap(), "keychain");
        assert!(!store.key_path().exists());
        assert!(store.keyref_path().is_file());
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );

        // A keychain that cannot store/return the key keeps the file intact.
        let temp2 = tempfile::tempdir().unwrap();
        let failing = MemoryKeychain::new();
        let store2 = VaultStore::with_keychain(temp2.path(), failing.clone(), None);
        store2
            .add_item("login", "Example", &secret, Some("https://example.com"))
            .unwrap();
        assert!(store2.key_path().is_file());
        failing
            .fails_store
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(store2.migrate_key("keychain").is_err());
        assert!(store2.key_path().is_file());
        assert!(!store2.keyref_path().exists());

        // Missing keychain entry with ciphertext fails closed and never mints a new key.
        let temp3 = tempfile::tempdir().unwrap();
        let kc3 = MemoryKeychain::new();
        let store3 = VaultStore::with_keychain(temp3.path(), kc3.clone(), Some("keychain"));
        store3
            .add_item("login", "Example", &secret, Some("https://example.com"))
            .unwrap();
        kc3.entries.lock().unwrap().clear();
        let error = store3.list_items().unwrap_err();
        assert!(error.to_string().contains("hermes vault key"), "{error}");
        assert!(!store3.key_path().exists());
    }

    #[test]
    fn keychain_clone_and_rename_adopt_entries_without_deleting_the_shared_source() {
        let _guard = test_guard();
        let temp = tempfile::tempdir().unwrap();
        let keychain = MemoryKeychain::new();
        let source = temp.path().join("source");
        fs::create_dir_all(&source).unwrap();
        let store = VaultStore::with_keychain(&source, keychain.clone(), Some("keychain"));
        let secret = serde_json::json!({"identifier_type": "email", "identifier": "u@example.com", "password": "keychain-pw"});
        let item = store
            .add_item("login", "Example", &secret, Some("https://example.com"))
            .unwrap();
        let source_ref = keychain::read_ref(&store.keyref_path())
            .unwrap()
            .expect("source keyref");
        assert_eq!(keychain.entries.lock().unwrap().len(), 1);

        let copy_vault = |target: &Path| {
            fs::create_dir_all(target.join(VAULT_DIR)).unwrap();
            fs::copy(store.vault_path(), target.join(VAULT_DIR).join(VAULT_FILE)).unwrap();
            fs::copy(
                store.keyref_path(),
                target.join(VAULT_DIR).join(KEYREF_FILE),
            )
            .unwrap();
        };

        // A --clone-all copy gets its own keychain entry; discarding it leaves the source entry.
        let clone = temp.path().join("clone");
        copy_vault(&clone);
        let clone_store = VaultStore::with_keychain(&clone, keychain.clone(), Some("keychain"));
        let handle = clone_store
            .own_copied_key(&clone)
            .unwrap()
            .expect("adopted entry");
        assert_ne!(handle.account, source_ref.account);
        assert_eq!(keychain.entries.lock().unwrap().len(), 2);
        let clone_ref = keychain::read_ref(&clone_store.keyref_path())
            .unwrap()
            .expect("clone keyref");
        assert_eq!(clone_ref.account, handle.account);
        assert_eq!(
            clone_ref.vault_dir,
            keychain::normalize_dir(&clone.join(VAULT_DIR))
        );
        assert_eq!(
            clone_store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );
        clone_store.discard_keychain_entry(&handle);
        assert_eq!(keychain.entries.lock().unwrap().len(), 1);
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );

        // A cloned/copied vault whose directory moved gets its own entry on first read; the
        // entry named by the copied pointer is never deleted because another copy may use it.
        let moved = temp.path().join("moved");
        let staged = temp.path().join("staged");
        copy_vault(&staged);
        fs::rename(&staged, &moved).unwrap();
        let moved_store = VaultStore::with_keychain(&moved, keychain.clone(), Some("keychain"));
        assert_eq!(
            moved_store.resolve_secret(&item.id).unwrap()["password"],
            "keychain-pw"
        );
        let moved_ref = keychain::read_ref(&moved_store.keyref_path())
            .unwrap()
            .expect("moved keyref");
        assert_ne!(moved_ref.account, source_ref.account);
        assert_eq!(
            moved_ref.vault_dir,
            keychain::normalize_dir(&moved.join(VAULT_DIR))
        );
        let entries = keychain.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries.contains_key(&(source_ref.service().to_owned(), source_ref.account.clone()))
        );
    }

    #[test]
    fn keychain_unavailable_falls_back_to_file_key() {
        let _guard = test_guard();
        struct UnavailableKeychain;
        impl KeychainBackend for UnavailableKeychain {
            fn label(&self) -> String {
                "unavailable".to_owned()
            }
            fn is_available(&self) -> bool {
                false
            }
            fn get_password(&self, _: &str, _: &str) -> Result<Option<String>, String> {
                Err("no keychain".to_owned())
            }
            fn set_password(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
                Err("no keychain".to_owned())
            }
            fn delete_password(&self, _: &str, _: &str) -> Result<bool, String> {
                Ok(false)
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let store =
            VaultStore::with_keychain(temp.path(), Arc::new(UnavailableKeychain), Some("keychain"));
        let secret = serde_json::json!({"identifier_type": "email", "identifier": "u@example.com", "password": "fallback-pw"});
        let item = store
            .add_item("login", "Example", &secret, Some("https://example.com"))
            .unwrap();
        assert!(store.key_path().is_file());
        assert!(!store.keyref_path().exists());
        assert_eq!(
            store.resolve_secret(&item.id).unwrap()["password"],
            "fallback-pw"
        );
        assert!(store.migrate_key("keychain").is_err());
        assert!(store.key_path().is_file());
    }

    #[test]
    fn secret_source_redaction_classifies_credentials_without_scrubbing_config() {
        let _guard = test_guard();
        let values = BTreeMap::from([
            ("VENDOR_TOKEN".to_owned(), "mxq7Tpl2vRw9Kd".to_owned()),
            (
                "DATABASE_URL".to_owned(),
                "postgres://reporting:Vb8wqLr2@db.internal:5432/prod".to_owned(),
            ),
            ("DB_PASSWORD".to_owned(), "correcthorse".to_owned()),
            ("API_KEY".to_owned(), "k3y-42".to_owned()),
            ("AUTH_MODE".to_owned(), "password".to_owned()),
            ("AUTH_PROVIDER".to_owned(), "localhost".to_owned()),
            ("SECRET_BACKEND".to_owned(), "bitwarden".to_owned()),
            ("AWS_REGION".to_owned(), "eu-central-1".to_owned()),
            (
                "GOOGLE_CREDENTIALS".to_owned(),
                "YWJjZGVmZ2hpamtsbW5vcA==\nYWJjZGVmZ2hpamtsbW5vcQ==".to_owned(),
            ),
        ]);
        register_secret_source_values_for("scope-src", &values);
        let opaque = redact_registered_values("token mxq7Tpl2vRw9Kd end");
        assert!(opaque.contains("«redacted-vault-secret»"), "{opaque}");
        let dsn = redact_registered_values("postgres://reporting:Vb8wqLr2@db.internal:5432/prod");
        assert!(!dsn.contains("Vb8wqLr2"), "{dsn}");
        assert!(!redact_registered_values("pw correcthorse").contains("correcthorse"));
        // Short values and mundane settings stay readable.
        assert_eq!(redact_registered_values("port k3y-42"), "port k3y-42");
        let settings =
            "password auth on localhost via bitwarden in eu-central-1; password config word";
        assert_eq!(redact_registered_values(settings), settings);
        assert!(
            !redact_registered_values("YWJjZGVmZ2hpamtsbW5vcQ==")
                .contains("YWJjZGVmZ2hpamtsbW5vcQ==")
        );
        clear_secret_values_for("scope-src");
    }
}
