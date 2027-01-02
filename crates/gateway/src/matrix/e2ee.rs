//! Bounded Matrix E2EE protocol seams, modelled on upstream
//! `plugins/platforms/matrix/adapter.py` (`_resolve_e2ee_mode`, `_CryptoStateStore`,
//! encrypted attachment upload/decrypt, encrypted-drop warnings, cross-signing recovery-key
//! bootstrap and the catch-up decrypted-backlog phase).
//!
//! The Rust port has no Olm/Megolm implementation. [`MatrixCrypto`] is the injectable seam a host
//! with a real crypto backend implements (event decryption, attachment encryption/decryption and
//! cross-signing); the adapter owns the observable protocol behaviour around it: E2EE mode
//! config, the encryption-info state-store cache with homeserver fallback, encrypted media
//! payload shapes, missing-metadata validation, warn-once encrypted drops, recovery-key output
//! files and backlog reporting.

use std::collections::{BTreeMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use serde_json::Value;

/// Install hint printed in E2EE diagnostics.
pub const E2EE_INSTALL_HINT: &str = "Install with: hermes pm install --extra matrix-e2ee (python-olm builds libolm: needs cmake + a C++ compiler)";

/// Resolved `e2ee_mode` (`required` / `optional` / `off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum E2eeMode {
    #[default]
    Off,
    Optional,
    Required,
}

impl E2eeMode {
    /// Normalize a configured mode value (upstream `_normalize_e2ee_mode`).
    pub fn normalize(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "required" | "require" | "true" | "1" | "yes" | "on" => Self::Required,
            "optional" | "prefer" | "preferred" => Self::Optional,
            _ => Self::Off,
        }
    }

    pub fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Optional => "optional",
            Self::Required => "required",
        }
    }
}

fn env_truthy(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("MATRIX_ENCRYPTION")
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "true" | "1" | "yes"))
}

/// Resolve the E2EE mode with `MATRIX_ENCRYPTION` backwards compatibility.
pub fn resolve_e2ee_mode(
    extra: &BTreeMap<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
) -> E2eeMode {
    let explicit = extra
        .get("e2ee_mode")
        .map(|value| match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env("MATRIX_E2EE_MODE")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    if let Some(explicit) = explicit {
        return E2eeMode::normalize(&explicit);
    }
    let legacy_enabled = match extra.get("encryption") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => {
            matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes"
            )
        }
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env_truthy(env),
    };
    if legacy_enabled {
        E2eeMode::Required
    } else {
        E2eeMode::Off
    }
}

/// Homeserver encryption-info query used when the state store has no cached room encryption.
#[async_trait]
pub trait EncryptionInfoSource: Send + Sync {
    /// `GET /rooms/{roomId}/state/m.room.encryption`; `Ok(None)` when the room is unencrypted,
    /// `Err` on a transient/API failure (never cached).
    async fn get_room_encryption(&self, room_id: &str) -> Result<Option<Value>, String>;
}

/// State-store shim handed to an Olm machine: caches room encryption info from the local store
/// or a homeserver state query, and reports all joined rooms as shared rooms for a single-user
/// bot (upstream `_CryptoStateStore`).
#[derive(Default)]
pub struct CryptoStateStore {
    joined_rooms: Mutex<HashSet<String>>,
    encryption_info: Mutex<BTreeMap<String, Value>>,
    source: Option<Arc<dyn EncryptionInfoSource>>,
}

impl std::fmt::Debug for CryptoStateStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CryptoStateStore")
            .field(
                "joined_rooms",
                &self
                    .joined_rooms
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .field(
                "cached_rooms",
                &self
                    .encryption_info
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len(),
            )
            .finish()
    }
}

impl CryptoStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach the homeserver encryption-info fallback query.
    #[must_use]
    pub fn with_source(mut self, source: Arc<dyn EncryptionInfoSource>) -> Self {
        self.source = Some(source);
        self
    }

    /// Replace the joined-room set (called after each sync or `get_joined_rooms`).
    pub fn set_joined_rooms(&self, rooms: impl IntoIterator<Item = String>) {
        let mut joined = self
            .joined_rooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        joined.clear();
        joined.extend(rooms);
    }

    pub fn add_joined_room(&self, room_id: &str) {
        self.joined_rooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(room_id.to_owned());
    }

    /// Seed/cache encryption info learned from a local store or an `m.room.encryption` state event.
    pub fn remember_encryption_info(&self, room_id: &str, info: Value) {
        if !info.is_null() {
            self.encryption_info
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(room_id.to_owned(), info);
        }
    }

    /// Cached room encryption content, if any.
    pub fn cached_encryption_info(&self, room_id: &str) -> Option<Value> {
        self.encryption_info
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(room_id)
            .cloned()
    }

    /// Encryption info for *room_id*: cached value, else the injected homeserver query (cached
    /// on success, failures and unencrypted `None` answers are not cached).
    pub async fn get_encryption_info(&self, room_id: &str) -> Option<Value> {
        if let Some(cached) = self.cached_encryption_info(room_id) {
            return Some(cached);
        }
        let source = self.source.clone()?;
        match source.get_room_encryption(room_id).await {
            Ok(Some(info)) if !info.is_null() => {
                self.remember_encryption_info(room_id, info.clone());
                Some(info)
            }
            _ => None,
        }
    }

    /// Whether a room is encrypted (has `m.room.encryption` state).
    pub async fn is_encrypted(&self, room_id: &str) -> bool {
        self.get_encryption_info(room_id).await.is_some()
    }

    /// Every joined room is shared by the single-user bot (upstream `find_shared_rooms`).
    pub fn find_shared_rooms(&self, _user_id: &str) -> Vec<String> {
        let mut rooms: Vec<String> = self
            .joined_rooms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect();
        rooms.sort();
        rooms
    }
}

/// Encrypted attachment metadata parsed from an inbound `m.room.message` `file` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedMediaMetadata {
    pub key: String,
    pub iv: String,
    pub sha256: String,
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Validate the `file` object of an encrypted media message. Returns `None` when any of
/// `key` / `iv` / `hashes.sha256` is missing, matching upstream's warning-and-skip behavior.
pub fn parse_encrypted_media_metadata(file: &Value) -> Option<EncryptedMediaMetadata> {
    let key_value = file.get("key");
    let key = match key_value {
        Some(Value::Object(object)) => {
            non_empty_string(object.get("k")).or_else(|| non_empty_string(object.get("key")))
        }
        other => non_empty_string(other),
    }?;
    let sha256 = non_empty_string(file.pointer("/hashes/sha256"))?;
    let iv = non_empty_string(file.get("iv"))?;
    Some(EncryptedMediaMetadata { key, iv, sha256 })
}

/// Inject `url` into the encrypted-file metadata returned by [`MatrixCrypto::encrypt_attachment`].
pub fn encrypted_file_with_url(mut encrypted: Value, mxc_url: &str) -> Option<Value> {
    let object = encrypted.as_object_mut()?;
    object.insert("url".to_owned(), Value::String(mxc_url.to_owned()));
    Some(encrypted)
}

/// Injectable Olm/Megolm crypto backend for the Rust host.
#[async_trait]
pub trait MatrixCrypto: Send + Sync {
    /// Decrypt one `m.room.encrypted` timeline event. Returns the decrypted event JSON (usually
    /// `{"type": "m.room.message", "content": {...}}`) or `None` when the room key is unknown.
    async fn decrypt_room_event(
        &self,
        room_id: &str,
        event: &Value,
    ) -> Result<Option<Value>, String>;

    /// Encrypt attachment bytes: `(ciphertext, serialized encrypted file metadata)`.
    async fn encrypt_attachment(&self, plaintext: &[u8]) -> Result<(Vec<u8>, Value), String>;

    /// Decrypt attachment bytes after metadata validation.
    async fn decrypt_attachment(
        &self,
        ciphertext: &[u8],
        metadata: &EncryptedMediaMetadata,
    ) -> Result<Vec<u8>, String>;

    /// Verify the account's cross-signing keys with a recovery key.
    async fn verify_recovery_key(&self, _recovery_key: &str) -> Result<(), String> {
        Ok(())
    }

    /// Own cross-signing public keys, or `None` when cross-signing was never bootstrapped.
    async fn own_cross_signing_public_keys(&self) -> Result<Option<Value>, String> {
        Ok(None)
    }

    /// Generate a new recovery key for cross-signing bootstrap.
    async fn generate_recovery_key(&self) -> Result<String, String> {
        Err("cross-signing bootstrap is not supported by this crypto backend".to_owned())
    }
}

/// Warnings for encrypted timeline events received without a decryptor, one per room per process
/// (upstream `_warn_encrypted_drops`). Existing entries in *warned* suppress duplicates.
pub fn encrypted_drop_warnings(
    sync: &Value,
    has_decryptor: bool,
    mode: E2eeMode,
    warned: &mut HashSet<String>,
) -> Vec<String> {
    if has_decryptor {
        return Vec::new();
    }
    let Some(join) = sync
        .get("rooms")
        .and_then(|rooms| rooms.get("join"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut room_ids: Vec<&String> = join.keys().collect();
    room_ids.sort();
    let mut warnings = Vec::new();
    for room_id in room_ids {
        if warned.contains(room_id) {
            continue;
        }
        let has_encrypted = join
            .get(room_id)
            .and_then(|room| room.get("timeline"))
            .and_then(|timeline| timeline.get("events"))
            .and_then(Value::as_array)
            .is_some_and(|events| {
                events.iter().any(|event| {
                    event.get("type").and_then(Value::as_str) == Some("m.room.encrypted")
                })
            });
        if !has_encrypted {
            continue;
        }
        warned.insert(room_id.clone());
        let cause = if mode == E2eeMode::Off {
            format!("{E2EE_INSTALL_HINT}, then set MATRIX_E2EE_MODE=optional (or required)")
        } else {
            format!(
                "E2EE mode is {} but the decryptor was not set up at connect; see the earlier Matrix E2EE warning for the cause",
                mode.as_str()
            )
        };
        warnings.push(format!(
            "Matrix: dropping encrypted messages in {room_id} — this process has no E2EE decryptor. {cause}. Without it, messages in encrypted rooms never reach the agent."
        ));
    }
    warnings
}

/// Usable one-time recovery-key output target, or why it cannot be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryKeyTarget {
    Path(PathBuf),
    NotConfigured,
    Exists,
    Unusable(String),
}

/// Resolve `MATRIX_RECOVERY_KEY_OUTPUT_FILE` to a writable one-time target.
pub fn recovery_key_output_target(env: &dyn Fn(&str) -> Option<String>) -> RecoveryKeyTarget {
    let Some(raw) = env("MATRIX_RECOVERY_KEY_OUTPUT_FILE")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return RecoveryKeyTarget::NotConfigured;
    };
    let path = expand_home(&raw);
    if path.exists() {
        return RecoveryKeyTarget::Exists;
    }
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return RecoveryKeyTarget::Unusable(error.to_string());
    }
    RecoveryKeyTarget::Path(path)
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Why writing a generated recovery key failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryKeyWriteError {
    Exists,
    Io(String),
}

/// Write a generated recovery key once with mode 0600, never overwriting an existing file
/// (upstream `_write_matrix_recovery_key_output_file`).
pub fn write_recovery_key_output_file(
    path: &Path,
    recovery_key: &str,
) -> Result<PathBuf, RecoveryKeyWriteError> {
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        return Err(RecoveryKeyWriteError::Io(error.to_string()));
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(RecoveryKeyWriteError::Exists);
        }
        Err(error) => return Err(RecoveryKeyWriteError::Io(error.to_string())),
    };
    if let Err(error) = writeln!(file, "{recovery_key}") {
        return Err(RecoveryKeyWriteError::Io(error.to_string()));
    }
    Ok(path.to_path_buf())
}

/// Result of cross-signing verification/bootstrap (non-fatal at connect).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrossSigningOutcome {
    /// `MATRIX_RECOVERY_KEY` verified the account's cross-signing keys.
    Verified,
    /// Recovery-key verification failed; the warning names the error, never the key.
    VerificationFailed(String),
    /// No recovery key configured and the account has cross-signing keys.
    OwnKeysPresent,
    /// No recovery key, no own keys and no output target: bootstrap skipped.
    BootstrapSkipped(RecoveryKeyTarget),
    /// No recovery key, no own keys; a new key was written to the one-time output file.
    Bootstrapped(PathBuf),
    /// Generating or writing the new key failed (non-fatal).
    BootstrapFailed(String),
}

/// Verify cross-signing with `MATRIX_RECOVERY_KEY`, or bootstrap a new key into
/// `MATRIX_RECOVERY_KEY_OUTPUT_FILE` (never overwritten, never logged).
pub async fn setup_cross_signing(
    crypto: &dyn MatrixCrypto,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> CrossSigningOutcome {
    if let Some(recovery_key) = env("MATRIX_RECOVERY_KEY")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return match crypto.verify_recovery_key(&recovery_key).await {
            Ok(()) => CrossSigningOutcome::Verified,
            Err(error) => CrossSigningOutcome::VerificationFailed(error),
        };
    }
    match crypto.own_cross_signing_public_keys().await {
        Ok(Some(_)) => return CrossSigningOutcome::OwnKeysPresent,
        Ok(None) => {}
        Err(error) => {
            // Key lookup failures still fall through to the no-key bootstrap path upstream.
            let _ = error;
        }
    }
    let target = recovery_key_output_target(env);
    let RecoveryKeyTarget::Path(path) = target.clone() else {
        return CrossSigningOutcome::BootstrapSkipped(target);
    };
    let recovery_key = match crypto.generate_recovery_key().await {
        Ok(key) => key,
        Err(error) => return CrossSigningOutcome::BootstrapFailed(error),
    };
    match write_recovery_key_output_file(&path, &recovery_key) {
        Ok(path) => CrossSigningOutcome::Bootstrapped(path),
        Err(RecoveryKeyWriteError::Exists) => {
            CrossSigningOutcome::BootstrapSkipped(RecoveryKeyTarget::Exists)
        }
        Err(RecoveryKeyWriteError::Io(error)) => CrossSigningOutcome::BootstrapFailed(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeSource {
        answers: Mutex<BTreeMap<String, Result<Option<Value>, String>>>,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl EncryptionInfoSource for FakeSource {
        async fn get_room_encryption(&self, room_id: &str) -> Result<Option<Value>, String> {
            self.calls.lock().unwrap().push(room_id.to_owned());
            self.answers
                .lock()
                .unwrap()
                .get(room_id)
                .cloned()
                .unwrap_or(Ok(None))
        }
    }

    #[test]
    fn e2ee_mode_resolution_prefers_explicit_then_legacy_encryption() {
        let none = |_: &str| None;
        let empty = BTreeMap::new();
        assert_eq!(resolve_e2ee_mode(&empty, &none), E2eeMode::Off);

        let extra = BTreeMap::from([("e2ee_mode".to_owned(), json!("optional"))]);
        assert_eq!(
            resolve_e2ee_mode(&extra, &|_| Some("required".into())),
            E2eeMode::Optional
        );
        assert_eq!(
            resolve_e2ee_mode(&empty, &|name| (name == "MATRIX_E2EE_MODE")
                .then(|| "prefer".into())),
            E2eeMode::Optional
        );
        for raw in ["required", "require", "true", "1", "yes", "on"] {
            assert_eq!(E2eeMode::normalize(raw), E2eeMode::Required, "{raw}");
        }
        assert_eq!(E2eeMode::normalize("off"), E2eeMode::Off);

        // Legacy MATRIX_ENCRYPTION / extra.encryption only applies without an explicit mode.
        assert_eq!(
            resolve_e2ee_mode(&empty, &|name| (name == "MATRIX_ENCRYPTION")
                .then(|| "true".into())),
            E2eeMode::Required
        );
        let legacy = BTreeMap::from([("encryption".to_owned(), json!(true))]);
        assert_eq!(resolve_e2ee_mode(&legacy, &none), E2eeMode::Required);
        let explicit_off = BTreeMap::from([
            ("encryption".to_owned(), json!(true)),
            ("e2ee_mode".to_owned(), json!("off")),
        ]);
        assert_eq!(resolve_e2ee_mode(&explicit_off, &none), E2eeMode::Off);
    }

    #[tokio::test]
    async fn crypto_state_store_caches_fallback_queries_and_lists_shared_rooms() {
        let source = Arc::new(FakeSource {
            answers: Mutex::new(BTreeMap::from([
                (
                    "!enc:example".to_owned(),
                    Ok(Some(json!({"algorithm": "m.megolm.v1.aes-sha2"}))),
                ),
                ("!plain:example".to_owned(), Ok(None)),
                ("!broken:example".to_owned(), Err("transient".to_owned())),
            ])),
            calls: Mutex::default(),
        });
        let store = CryptoStateStore::new().with_source(source.clone());
        store.add_joined_room("!enc:example");
        store.add_joined_room("!plain:example");
        assert_eq!(
            store.find_shared_rooms("@bot:example"),
            vec!["!enc:example".to_owned(), "!plain:example".to_owned()]
        );
        assert!(store.is_encrypted("!enc:example").await);
        assert!(store.is_encrypted("!enc:example").await);
        assert_eq!(store.find_shared_rooms("@other:example").len(), 2);
        // Cached answer means one homeserver query only.
        assert_eq!(source.calls.lock().unwrap().as_slice(), ["!enc:example"]);
        assert!(!store.is_encrypted("!plain:example").await);
        assert!(!store.is_encrypted("!broken:example").await);
        assert!(!store.is_encrypted("!missing:example").await);
        // Failures and unencrypted answers are not cached, so a later state change is visible.
        assert!(
            source
                .calls
                .lock()
                .unwrap()
                .contains(&"!broken:example".to_owned())
        );
        let calls = source.calls.lock().unwrap().len();
        assert!(!store.is_encrypted("!plain:example").await);
        assert_eq!(source.calls.lock().unwrap().len(), calls + 1);

        // Local state-store info wins without querying the homeserver.
        store.remember_encryption_info(
            "!local:example",
            json!({"algorithm": "m.megolm.v1.aes-sha2"}),
        );
        assert!(store.is_encrypted("!local:example").await);
        assert!(
            !source
                .calls
                .lock()
                .unwrap()
                .contains(&"!local:example".to_owned())
        );
        store.set_joined_rooms(["!local:example".to_owned()]);
        assert_eq!(
            store.find_shared_rooms("@bot:example"),
            vec!["!local:example".to_owned()]
        );
    }

    #[test]
    fn encrypted_media_metadata_validation_accepts_spec_and_mautrix_shapes() {
        assert_eq!(
            parse_encrypted_media_metadata(&json!({
                "key": {"k": "key"},
                "iv": "iv",
                "hashes": {"sha256": "hash"},
                "url": "mxc://example/enc",
            })),
            Some(EncryptedMediaMetadata {
                key: "key".into(),
                iv: "iv".into(),
                sha256: "hash".into(),
            })
        );
        assert_eq!(
            parse_encrypted_media_metadata(&json!({
                "key": {"key": "spec-key"},
                "iv": "iv",
                "hashes": {"sha256": "hash"},
            })),
            Some(EncryptedMediaMetadata {
                key: "spec-key".into(),
                iv: "iv".into(),
                sha256: "hash".into(),
            })
        );
        for file in [
            json!({"iv": "iv", "hashes": {"sha256": "h"}}),
            json!({"key": {"k": "k"}, "hashes": {"sha256": "h"}}),
            json!({"key": {"k": "k"}, "iv": "iv", "hashes": {}}),
            json!({"key": {"k": "  "}, "iv": "iv", "hashes": {"sha256": "h"}}),
        ] {
            assert_eq!(parse_encrypted_media_metadata(&file), None, "{file}");
        }
        let with_url =
            encrypted_file_with_url(json!({"v": "v2", "key": {"k": "k"}}), "mxc://example/up")
                .unwrap();
        assert_eq!(with_url["url"], json!("mxc://example/up"));
        assert!(encrypted_file_with_url(json!("not-an-object"), "mxc://example/up").is_none());
    }

    #[test]
    fn encrypted_drop_warnings_are_once_per_room_and_mode_specific() {
        let sync = json!({"rooms": {"join": {
            "!enc:example": {"timeline": {"events": [
                {"type": "m.room.message", "content": {"body": "hi"}},
                {"type": "m.room.encrypted", "content": {}},
            ]}},
            "!plain:example": {"timeline": {"events": [{"type": "m.room.message"}]}},
        }}});
        let mut warned = HashSet::new();
        let warnings = encrypted_drop_warnings(&sync, false, E2eeMode::Off, &mut warned);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("!enc:example"), "{}", warnings[0]);
        assert!(
            warnings[0].contains("MATRIX_E2EE_MODE=optional"),
            "{}",
            warnings[0]
        );
        assert!(encrypted_drop_warnings(&sync, false, E2eeMode::Off, &mut warned).is_empty());

        let mut warned = HashSet::new();
        let warnings = encrypted_drop_warnings(&sync, false, E2eeMode::Required, &mut warned);
        assert!(
            warnings[0].contains("E2EE mode is required"),
            "{}",
            warnings[0]
        );
        // With a decryptor attached nothing is dropped and no warning fires.
        let mut warned = HashSet::new();
        assert!(encrypted_drop_warnings(&sync, true, E2eeMode::Required, &mut warned).is_empty());
        assert!(warned.is_empty());
    }

    struct FakeCrypto {
        verify: Result<(), String>,
        own_keys: Option<Value>,
        generated: Result<String, String>,
        encrypted: Value,
    }

    #[async_trait]
    impl MatrixCrypto for FakeCrypto {
        async fn decrypt_room_event(
            &self,
            _room_id: &str,
            event: &Value,
        ) -> Result<Option<Value>, String> {
            Ok(Some(json!({
                "event_id": event.get("event_id").cloned().unwrap_or(Value::Null),
                "type": "m.room.message",
                "sender": event.get("sender").cloned().unwrap_or(Value::Null),
                "content": {"msgtype": "m.text", "body": "decrypted"},
            })))
        }

        async fn encrypt_attachment(&self, plaintext: &[u8]) -> Result<(Vec<u8>, Value), String> {
            let mut ciphertext = b"enc:".to_vec();
            ciphertext.extend_from_slice(plaintext);
            Ok((ciphertext, self.encrypted.clone()))
        }

        async fn decrypt_attachment(
            &self,
            ciphertext: &[u8],
            metadata: &EncryptedMediaMetadata,
        ) -> Result<Vec<u8>, String> {
            if metadata.key != "key" || metadata.iv != "iv" || metadata.sha256 != "hash" {
                return Err("bad metadata".to_owned());
            }
            ciphertext
                .strip_prefix(b"enc:")
                .map(<[u8]>::to_vec)
                .ok_or_else(|| "bad ciphertext".to_owned())
        }

        async fn verify_recovery_key(&self, _recovery_key: &str) -> Result<(), String> {
            self.verify.clone()
        }

        async fn own_cross_signing_public_keys(&self) -> Result<Option<Value>, String> {
            Ok(self.own_keys.clone())
        }

        async fn generate_recovery_key(&self) -> Result<String, String> {
            self.generated.clone()
        }
    }

    fn fake_crypto() -> FakeCrypto {
        FakeCrypto {
            verify: Ok(()),
            own_keys: None,
            generated: Ok("RECOVERY-SECRET".to_owned()),
            encrypted: json!({
                "key": {"k": "key"},
                "iv": "iv",
                "hashes": {"sha256": "hash"},
                "v": "v2",
            }),
        }
    }

    #[tokio::test]
    async fn cross_signing_verifies_with_recovery_key_and_bootstraps_once() {
        let crypto = fake_crypto();
        let env = |name: &str| (name == "MATRIX_RECOVERY_KEY").then(|| "KEY".to_owned());
        assert_eq!(
            setup_cross_signing(&crypto, &env).await,
            CrossSigningOutcome::Verified
        );

        let failing = FakeCrypto {
            verify: Err("Key MAC does not match".to_owned()),
            ..fake_crypto()
        };
        assert_eq!(
            setup_cross_signing(&failing, &env).await,
            CrossSigningOutcome::VerificationFailed("Key MAC does not match".to_owned())
        );

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("matrix").join("recovery.key");
        let target_text = target.to_string_lossy().into_owned();
        let env =
            |name: &str| (name == "MATRIX_RECOVERY_KEY_OUTPUT_FILE").then(|| target_text.clone());
        assert_eq!(
            setup_cross_signing(&crypto, &env).await,
            CrossSigningOutcome::Bootstrapped(target.clone())
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "RECOVERY-SECRET\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        // Existing output file is never overwritten; bootstrap skips.
        assert_eq!(
            setup_cross_signing(&crypto, &env).await,
            CrossSigningOutcome::BootstrapSkipped(RecoveryKeyTarget::Exists)
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "RECOVERY-SECRET\n"
        );
        // Missing output target skips with no key generated.
        let none = |_: &str| None;
        assert_eq!(
            setup_cross_signing(&crypto, &none).await,
            CrossSigningOutcome::BootstrapSkipped(RecoveryKeyTarget::NotConfigured)
        );
        let existing_keys = FakeCrypto {
            own_keys: Some(json!({"master_key": "abc"})),
            ..fake_crypto()
        };
        assert_eq!(
            setup_cross_signing(&existing_keys, &none).await,
            CrossSigningOutcome::OwnKeysPresent
        );
        std::fs::remove_file(&target).unwrap();
        let failed_generation = FakeCrypto {
            generated: Err("boom".to_owned()),
            ..fake_crypto()
        };
        assert_eq!(
            setup_cross_signing(&failed_generation, &env).await,
            CrossSigningOutcome::BootstrapFailed("boom".to_owned())
        );
    }
}
