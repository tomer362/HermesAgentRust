//! DM pairing store, ported from upstream `gateway/pairing.py` (`PairingStore`).
//!
//! An unknown sender who DMs the bot gets a one-time code; the operator approves it with
//! `hermes pairing approve <platform> <code>` and the sender is then authorized on that platform.
//! Files live in `<profile>/platforms/pairing/`: `{platform}-pending.json`,
//! `{platform}-approved.json`, plus the shared `_rate_limits.json` and `_declined.json`, in
//! upstream's JSON shapes. Only a salted SHA-256 hash of each code is stored.
//!
//! Not ported: the cross-process file lock (writes are atomic replacements serialized inside
//! this process only), the legacy `pairing/` directory migration, WhatsApp identifier aliases,
//! and mirroring approvals into a configured `*_ALLOWED_USERS` list.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Unambiguous code alphabet (no 0/O, 1/I).
pub const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const CODE_LENGTH: usize = 8;
pub const CODE_TTL_SECONDS: f64 = 3600.0;
pub const RATE_LIMIT_SECONDS: f64 = 600.0;
pub const LOCKOUT_SECONDS: f64 = 3600.0;
pub const MAX_PENDING_PER_PLATFORM: usize = 3;
pub const MAX_FAILED_ATTEMPTS: i64 = 5;
pub const DECLINE_DEDUPE_SECONDS: f64 = 24.0 * 3600.0;

type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

fn system_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// One pending request as `list_pending` reports it (the code itself is never returned).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRequest {
    pub platform: String,
    /// Server-side id usable with [`PairingStore::approve_request`]; empty for legacy entries.
    pub request_id: String,
    pub user_id: String,
    pub user_name: String,
    pub age_minutes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedUser {
    pub platform: String,
    pub user_id: String,
    pub user_name: String,
}

/// `{user_id, user_name}` of a request that was just approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    pub user_id: String,
    pub user_name: String,
}

#[derive(Clone)]
pub struct PairingStore {
    dir: PathBuf,
    /// Non-default profile name, for the `hermes -p <name> pairing approve` hint.
    profile: Option<String>,
    lock: Arc<Mutex<()>>,
    clock: Clock,
}

impl std::fmt::Debug for PairingStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairingStore")
            .field("dir", &self.dir)
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

/// `<profile>/platforms/pairing`, upstream `get_hermes_dir("platforms/pairing", "pairing")`.
pub fn pairing_dir(profile_root: &Path) -> PathBuf {
    profile_root.join("platforms").join("pairing")
}

fn normalize_user_id(user_id: &str) -> String {
    user_id.trim().to_owned()
}

fn ids_match(left: &str, right: &str) -> bool {
    let left = normalize_user_id(left);
    !left.is_empty() && left == normalize_user_id(right)
}

fn hash_code(code: &str, salt: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt);
    hasher.update(code.as_bytes());
    to_hex(&hasher.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Cryptographically random bytes from the OS (UUIDv4 draws them from `getrandom`).
fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count + 16);
    while bytes.len() < count {
        bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    bytes.truncate(count);
    bytes
}

fn new_code() -> String {
    // 256 is a multiple of the 32-letter alphabet, so `byte % 32` is unbiased.
    random_bytes(CODE_LENGTH)
        .into_iter()
        .map(|byte| char::from(ALPHABET[usize::from(byte) % ALPHABET.len()]))
        .collect()
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

fn created_at(entry: &Value) -> Option<f64> {
    number(entry.get("created_at"))
}

fn is_hashed(entry: &Value) -> bool {
    entry.get("salt").is_some_and(Value::is_string)
        && entry.get("hash").is_some_and(Value::is_string)
}

fn text_field(entry: &Value, name: &str) -> String {
    entry
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl PairingStore {
    pub fn open(profile_root: &Path, profile: Option<&str>) -> io::Result<Self> {
        Self::at(pairing_dir(profile_root), profile)
    }

    pub fn at(dir: PathBuf, profile: Option<&str>) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            profile: profile
                .filter(|name| !name.is_empty() && *name != "default")
                .map(str::to_owned),
            lock: Arc::default(),
            clock: Arc::new(system_now),
        })
    }

    /// Replace the clock (seconds since the epoch); for tests.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Profile name this store is scoped to, when it is not the default one.
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn guard(&self) -> MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn pending_path(&self, platform: &str) -> PathBuf {
        self.dir.join(format!("{platform}-pending.json"))
    }

    fn approved_path(&self, platform: &str) -> PathBuf {
        self.dir.join(format!("{platform}-approved.json"))
    }

    fn limits_path(&self) -> PathBuf {
        self.dir.join("_rate_limits.json")
    }

    fn declined_path(&self) -> PathBuf {
        self.dir.join("_declined.json")
    }

    /// A JSON object; empty when missing, malformed, unreadable or not an object.
    fn load(path: &Path) -> Map<String, Value> {
        let Ok(bytes) = fs::read(path) else {
            return Map::new();
        };
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        match serde_json::from_slice(bytes) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    }

    /// Like [`Self::load`], but reports whether an existing file was readable as an object.
    fn load_strict(path: &Path) -> (Map<String, Value>, bool) {
        match fs::read(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Map::new(), true),
            Err(_) => (Map::new(), false),
            Ok(bytes) => {
                let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
                match serde_json::from_slice(bytes) {
                    Ok(Value::Object(map)) => (map, true),
                    _ => (Map::new(), false),
                }
            }
        }
    }

    /// Atomic replace with owner-only permissions, as upstream's `atomic_json_write(mode=0o600)`.
    fn save(&self, path: &Path, data: &Map<String, Value>) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer_pretty(&mut file, data)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    fn cleanup_expired(&self, platform: &str) -> io::Result<()> {
        let path = self.pending_path(platform);
        let pending = Self::load(&path);
        let now = self.now();
        let live: Map<String, Value> = pending
            .iter()
            .filter(|(_, entry)| created_at(entry).is_some_and(|at| now - at <= CODE_TTL_SECONDS))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if live.len() != pending.len() {
            self.save(&path, &live)?;
        }
        Ok(())
    }

    fn platforms(&self, platform: Option<&str>, suffix: &str) -> Vec<String> {
        if let Some(platform) = platform {
            return vec![platform.to_owned()];
        }
        let tail = format!("-{suffix}.json");
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.strip_suffix(&tail).map(str::to_owned)
            })
            .filter(|name| !name.starts_with('_'))
            .collect();
        names.sort();
        names
    }

    // ----- Approved users -----

    pub fn is_approved(&self, platform: &str, user_id: &str) -> bool {
        let _guard = self.guard();
        Self::load(&self.approved_path(platform))
            .keys()
            .any(|approved| ids_match(approved, user_id))
    }

    pub fn list_approved(&self, platform: Option<&str>) -> Vec<ApprovedUser> {
        self.platforms(platform, "approved")
            .into_iter()
            .flat_map(|platform| {
                Self::load(&self.approved_path(&platform)).into_iter().map(
                    move |(user_id, info)| ApprovedUser {
                        platform: platform.clone(),
                        user_id,
                        user_name: text_field(&info, "user_name"),
                    },
                )
            })
            .collect()
    }

    fn approve_user(&self, platform: &str, user_id: &str, user_name: &str) -> io::Result<()> {
        let path = self.approved_path(platform);
        let mut approved = Self::load(&path);
        approved.retain(|existing, _| !ids_match(existing, user_id));
        approved.insert(
            normalize_user_id(user_id),
            json!({"user_name": user_name, "approved_at": self.now()}),
        );
        self.save(&path, &approved)
    }

    /// Remove a user and invalidate their pending codes. `Ok(true)` when the user was approved.
    pub fn revoke(&self, platform: &str, user_id: &str) -> io::Result<bool> {
        let _guard = self.guard();
        let path = self.approved_path(platform);
        let mut approved = Self::load(&path);
        if !approved.keys().any(|existing| ids_match(existing, user_id)) {
            return Ok(false);
        }
        // An unexpired code issued before the revoke would otherwise re-grant access.
        let pending_path = self.pending_path(platform);
        let (mut pending, readable) = Self::load_strict(&pending_path);
        let before = pending.len();
        pending.retain(|_, entry| {
            !entry
                .get("user_id")
                .and_then(Value::as_str)
                .is_some_and(|pending_user| ids_match(pending_user, user_id))
        });
        if pending.len() != before || !readable {
            self.save(&pending_path, &pending)?;
        }
        approved.retain(|existing, _| !ids_match(existing, user_id));
        self.save(&path, &approved)?;
        Ok(true)
    }

    // ----- Pending codes -----

    fn finish_approval(
        &self,
        platform: &str,
        mut pending: Map<String, Value>,
        key: &str,
    ) -> io::Result<Approval> {
        let entry = pending.remove(key).unwrap_or(Value::Null);
        self.save(&self.pending_path(platform), &pending)?;
        self.reset_failed_attempts(platform)?;
        let approval = Approval {
            user_id: text_field(&entry, "user_id"),
            user_name: text_field(&entry, "user_name"),
        };
        self.approve_user(platform, &approval.user_id, &approval.user_name)?;
        Ok(approval)
    }

    /// A fresh code for `user_id`, or `None` when the user is rate-limited, the platform has
    /// [`MAX_PENDING_PER_PLATFORM`] codes outstanding, or the platform is locked out.
    pub fn generate_code(
        &self,
        platform: &str,
        user_id: &str,
        user_name: &str,
    ) -> io::Result<Option<String>> {
        let _guard = self.guard();
        self.cleanup_expired(platform)?;
        if self.is_locked_out(platform) || self.is_rate_limited(platform, user_id) {
            return Ok(None);
        }
        let path = self.pending_path(platform);
        let mut pending = Self::load(&path);
        if pending.len() >= MAX_PENDING_PER_PLATFORM {
            return Ok(None);
        }
        let code = new_code();
        let salt = random_bytes(16);
        pending.insert(
            to_hex(&random_bytes(8)),
            json!({
                "hash": hash_code(&code, &salt),
                "salt": to_hex(&salt),
                "user_id": normalize_user_id(user_id),
                "user_name": user_name,
                "created_at": self.now(),
            }),
        );
        self.save(&path, &pending)?;
        self.record_rate_limit_locked(platform, user_id)?;
        Ok(Some(code))
    }

    /// Approve a DM'd code. `None` when the code is unknown or expired, or the platform is locked
    /// out (tell them apart with [`Self::lockout_remaining`]). Whitespace inside the code is ignored
    /// and letters are matched case-insensitively.
    pub fn approve_code(&self, platform: &str, code: &str) -> io::Result<Option<Approval>> {
        let _guard = self.guard();
        self.cleanup_expired(platform)?;
        let code: String = code.split_whitespace().collect::<String>().to_uppercase();
        if self.is_locked_out(platform) {
            return Ok(None);
        }
        let pending = Self::load(&self.pending_path(platform));
        let matched = pending.iter().find_map(|(key, entry)| {
            if !is_hashed(entry) {
                return None;
            }
            let salt = from_hex(entry.get("salt")?.as_str()?)?;
            let expected = entry.get("hash")?.as_str()?;
            bool::from(
                hash_code(&code, &salt)
                    .as_bytes()
                    .ct_eq(expected.as_bytes()),
            )
            .then(|| key.clone())
        });
        match matched {
            Some(key) => self.finish_approval(platform, pending, &key).map(Some),
            None => {
                self.record_failed_attempt(platform)?;
                Ok(None)
            }
        }
    }

    /// Whether `value` looks like a request id from `list_pending` (16 hex digits).
    pub fn looks_like_request_id(value: &str) -> bool {
        let value = value.trim();
        value.len() == 16 && value.chars().all(|ch| ch.is_ascii_hexdigit())
    }

    /// Approve by server-side request id. Neither counted toward nor gated by the lockout.
    pub fn approve_request(
        &self,
        platform: &str,
        request_id: &str,
    ) -> io::Result<Option<Approval>> {
        let _guard = self.guard();
        self.cleanup_expired(platform)?;
        let request_id = request_id.trim().to_ascii_lowercase();
        if request_id.is_empty() {
            return Ok(None);
        }
        let pending = Self::load(&self.pending_path(platform));
        let matched = pending
            .iter()
            .find(|(key, entry)| {
                is_hashed(entry)
                    && bool::from(
                        key.to_ascii_lowercase()
                            .as_bytes()
                            .ct_eq(request_id.as_bytes()),
                    )
            })
            .map(|(key, _)| key.clone());
        match matched {
            Some(key) => self.finish_approval(platform, pending, &key).map(Some),
            None => Ok(None),
        }
    }

    pub fn list_pending(&self, platform: Option<&str>) -> io::Result<Vec<PendingRequest>> {
        let _guard = self.guard();
        let mut results = Vec::new();
        for platform in self.platforms(platform, "pending") {
            self.cleanup_expired(&platform)?;
            for (key, info) in Self::load(&self.pending_path(&platform)) {
                let Some(created) = created_at(&info) else {
                    continue;
                };
                #[allow(clippy::cast_possible_truncation)]
                let age_minutes = ((self.now() - created) / 60.0) as i64;
                results.push(PendingRequest {
                    platform: platform.clone(),
                    request_id: if is_hashed(&info) { key } else { String::new() },
                    user_id: text_field(&info, "user_id"),
                    user_name: text_field(&info, "user_name"),
                    age_minutes,
                });
            }
        }
        Ok(results)
    }

    /// Clear every pending request; returns how many were removed.
    pub fn clear_pending(&self, platform: Option<&str>) -> io::Result<usize> {
        let _guard = self.guard();
        let mut count = 0;
        for platform in self.platforms(platform, "pending") {
            let path = self.pending_path(&platform);
            count += Self::load(&path).len();
            self.save(&path, &Map::new())?;
        }
        Ok(count)
    }

    // ----- Rate limiting and lockout -----

    fn limits(&self) -> Map<String, Value> {
        Self::load(&self.limits_path())
    }

    pub fn is_rate_limited(&self, platform: &str, user_id: &str) -> bool {
        let limits = self.limits();
        let user = normalize_user_id(user_id);
        !user.is_empty()
            && number(limits.get(&format!("{platform}:{user}")))
                .is_some_and(|stamp| self.now() - stamp < RATE_LIMIT_SECONDS)
    }

    fn record_rate_limit_locked(&self, platform: &str, user_id: &str) -> io::Result<()> {
        let user = normalize_user_id(user_id);
        if user.is_empty() {
            return Ok(());
        }
        let mut limits = self.limits();
        limits.insert(format!("{platform}:{user}"), json!(self.now()));
        self.save(&self.limits_path(), &limits)
    }

    /// Stamp a sender so later messages inside the window are silently ignored.
    pub fn record_rate_limit(&self, platform: &str, user_id: &str) -> io::Result<()> {
        let _guard = self.guard();
        self.record_rate_limit_locked(platform, user_id)
    }

    pub fn has_recent_decline(&self, platform: &str, user_id: &str) -> bool {
        let stamps = Self::load(&self.declined_path());
        number(stamps.get(&format!("{platform}:{}", normalize_user_id(user_id))))
            .is_some_and(|stamp| self.now() - stamp < DECLINE_DEDUPE_SECONDS)
    }

    /// Stamp a declined sender and prune expired stamps. Callers stamp before sending.
    pub fn record_decline(&self, platform: &str, user_id: &str) -> io::Result<()> {
        let _guard = self.guard();
        let now = self.now();
        let mut stamps: Map<String, Value> = Self::load(&self.declined_path())
            .into_iter()
            .filter(|(_, stamp)| {
                stamp
                    .as_f64()
                    .is_some_and(|at| now - at < DECLINE_DEDUPE_SECONDS)
            })
            .collect();
        stamps.insert(
            format!("{platform}:{}", normalize_user_id(user_id)),
            json!(now),
        );
        self.save(&self.declined_path(), &stamps)
    }

    fn lockout_until(&self, platform: &str) -> f64 {
        number(self.limits().get(&format!("_lockout:{platform}"))).unwrap_or(0.0)
    }

    pub fn is_locked_out(&self, platform: &str) -> bool {
        self.now() < self.lockout_until(platform)
    }

    /// Whole minutes until the platform's lockout clears, or `None` when it is not locked out.
    pub fn lockout_remaining_minutes(&self, platform: &str) -> Option<i64> {
        let remaining = self.lockout_until(platform) - self.now();
        #[allow(clippy::cast_possible_truncation)]
        (remaining > 0.0).then_some((remaining as i64) / 60)
    }

    fn record_failed_attempt(&self, platform: &str) -> io::Result<()> {
        let mut limits = self.limits();
        let key = format!("_failures:{platform}");
        let fails = limits.get(&key).and_then(Value::as_i64).unwrap_or(0) + 1;
        limits.insert(key.clone(), json!(fails));
        if fails >= MAX_FAILED_ATTEMPTS {
            limits.insert(
                format!("_lockout:{platform}"),
                json!(self.now() + LOCKOUT_SECONDS),
            );
            limits.insert(key, json!(0));
            eprintln!(
                "[pairing] Platform {platform} locked out for {LOCKOUT_SECONDS:.0}s after {MAX_FAILED_ATTEMPTS} failed attempts"
            );
        }
        self.save(&self.limits_path(), &limits)
    }

    fn reset_failed_attempts(&self, platform: &str) -> io::Result<()> {
        let mut limits = self.limits();
        let key = format!("_failures:{platform}");
        if limits.get(&key).and_then(Value::as_i64).unwrap_or(0) != 0 {
            limits.insert(key, json!(0));
            self.save(&self.limits_path(), &limits)?;
        }
        Ok(())
    }
}

/// `-p <profile> ` when the store belongs to a non-default profile.
pub fn profile_arg(store: &PairingStore) -> String {
    store
        .profile()
        .map(|name| format!("-p {name} "))
        .unwrap_or_default()
}

/// The DM a first-time sender receives (upstream `pairing_code_reply`).
pub fn code_reply(platform: &str, code: &str, profile_arg: &str) -> String {
    #[allow(clippy::cast_possible_truncation)]
    let hours = ((CODE_TTL_SECONDS as i64) / 3600).max(1);
    let validity = if hours == 1 {
        format!("{hours} hour")
    } else {
        format!("{hours} hours")
    };
    let approve_cmd = format!("hermes {profile_arg}pairing approve {platform} {code}");
    format!(
        "Hi! I don't recognize you yet, so I can't reply until the person running this bot approves you.\n\nYour pairing code: `{code}` (valid for {validity})\n\nIf you run this bot, open a terminal and run: `{approve_cmd}`. Otherwise send that command to the bot owner. After approval, send your message again."
    )
}

pub const RATE_LIMITED_REPLY: &str =
    "Too many pairing requests right now. Wait a few minutes, then send your message again.";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture {
        _dir: tempfile::TempDir,
        store: PairingStore,
        clock: Arc<AtomicU64>,
    }

    impl Fixture {
        fn advance(&self, seconds: u64) {
            self.clock.fetch_add(seconds, Ordering::SeqCst);
        }
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let clock = Arc::new(AtomicU64::new(1_000_000));
        let reader = clock.clone();
        #[allow(clippy::cast_precision_loss)]
        let store = PairingStore::open(dir.path(), None)
            .unwrap()
            .with_clock(move || reader.load(Ordering::SeqCst) as f64);
        Fixture {
            _dir: dir,
            store,
            clock,
        }
    }

    #[test]
    fn codes_use_the_alphabet_and_only_hashes_are_stored() {
        let f = fixture();
        let code = f
            .store
            .generate_code("telegram", "42", "Ann")
            .unwrap()
            .unwrap();
        assert_eq!(code.len(), CODE_LENGTH);
        assert!(code.bytes().all(|byte| ALPHABET.contains(&byte)));
        let raw = fs::read_to_string(f.store.dir().join("telegram-pending.json")).unwrap();
        assert!(!raw.contains(&code));
        let pending = f.store.list_pending(None).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].user_id, "42");
        assert!(PairingStore::looks_like_request_id(&pending[0].request_id));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(f.store.dir().join("telegram-pending.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn approving_a_spaced_lowercase_code_authorizes_the_user() {
        let f = fixture();
        let code = f
            .store
            .generate_code("telegram", "42", "Ann")
            .unwrap()
            .unwrap();
        assert!(!f.store.is_approved("telegram", "42"));
        let spaced: String = code
            .to_lowercase()
            .chars()
            .flat_map(|ch| [ch, ' '])
            .collect();
        let approval = f.store.approve_code("telegram", &spaced).unwrap().unwrap();
        assert_eq!(approval.user_id, "42");
        assert_eq!(approval.user_name, "Ann");
        assert!(f.store.is_approved("telegram", "42"));
        assert!(!f.store.is_approved("discord", "42"));
        assert!(f.store.list_pending(None).unwrap().is_empty());
        // A code works once.
        assert!(f.store.approve_code("telegram", &code).unwrap().is_none());
    }

    #[test]
    fn request_ids_approve_without_the_code() {
        let f = fixture();
        f.store.generate_code("telegram", "7", "").unwrap().unwrap();
        let id = f.store.list_pending(Some("telegram")).unwrap()[0]
            .request_id
            .to_uppercase();
        assert!(f.store.approve_request("telegram", &id).unwrap().is_some());
        assert!(f.store.is_approved("telegram", "7"));
    }

    #[test]
    fn rate_limit_pending_cap_and_expiry() {
        let f = fixture();
        assert!(
            f.store
                .generate_code("telegram", "1", "")
                .unwrap()
                .is_some()
        );
        assert!(
            f.store
                .generate_code("telegram", "1", "")
                .unwrap()
                .is_none()
        );
        assert!(f.store.is_rate_limited("telegram", "1"));
        assert!(
            f.store
                .generate_code("telegram", "2", "")
                .unwrap()
                .is_some()
        );
        assert!(
            f.store
                .generate_code("telegram", "3", "")
                .unwrap()
                .is_some()
        );
        // Three outstanding codes fill the platform.
        assert!(
            f.store
                .generate_code("telegram", "4", "")
                .unwrap()
                .is_none()
        );
        assert!(!f.store.is_rate_limited("telegram", "4"));
        f.advance(3601);
        assert!(f.store.list_pending(None).unwrap().is_empty());
        assert!(
            f.store
                .generate_code("telegram", "4", "")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn five_failures_lock_out_even_a_valid_code_and_success_resets_the_streak() {
        let f = fixture();
        let code = f.store.generate_code("telegram", "1", "").unwrap().unwrap();
        for _ in 0..4 {
            assert!(f.store.approve_code("telegram", "WRONG").unwrap().is_none());
        }
        assert!(!f.store.is_locked_out("telegram"));
        assert!(f.store.approve_code("telegram", "WRONG").unwrap().is_none());
        assert!(f.store.is_locked_out("telegram"));
        assert_eq!(f.store.lockout_remaining_minutes("telegram"), Some(60));
        assert!(f.store.approve_code("telegram", &code).unwrap().is_none());
        assert!(
            f.store
                .generate_code("telegram", "9", "")
                .unwrap()
                .is_none()
        );
        f.advance(3601);
        // The code expired meanwhile; a fresh one approves and clears the failure streak.
        let code = f.store.generate_code("telegram", "1", "").unwrap().unwrap();
        assert!(f.store.approve_code("telegram", "WRONG").unwrap().is_none());
        assert!(f.store.approve_code("telegram", &code).unwrap().is_some());
        let limits = PairingStore::load(&f.store.limits_path());
        assert_eq!(limits["_failures:telegram"], json!(0));
    }

    #[test]
    fn revoke_drops_the_user_and_their_outstanding_codes() {
        let f = fixture();
        let code = f.store.generate_code("telegram", "1", "").unwrap().unwrap();
        f.store.approve_code("telegram", &code).unwrap().unwrap();
        f.advance(601);
        f.store.generate_code("telegram", "1", "").unwrap().unwrap();
        assert!(f.store.revoke("telegram", " 1 ").unwrap());
        assert!(!f.store.is_approved("telegram", "1"));
        assert!(f.store.list_pending(None).unwrap().is_empty());
        assert!(!f.store.revoke("telegram", "1").unwrap());
    }

    #[test]
    fn declines_are_deduplicated_for_a_day() {
        let f = fixture();
        assert!(!f.store.has_recent_decline("telegram", "1"));
        f.store.record_decline("telegram", "1").unwrap();
        assert!(f.store.has_recent_decline("telegram", "1"));
        f.advance(24 * 3600);
        assert!(!f.store.has_recent_decline("telegram", "1"));
    }

    #[test]
    fn clear_pending_counts_every_platform_and_lists_use_upstream_files() {
        let f = fixture();
        f.store.generate_code("telegram", "1", "").unwrap().unwrap();
        f.store.generate_code("discord", "1", "").unwrap().unwrap();
        assert_eq!(f.store.clear_pending(None).unwrap(), 2);
        assert_eq!(f.store.clear_pending(None).unwrap(), 0);
        fs::write(
            f.store.dir().join("slack-approved.json"),
            r#"{"U1": {"user_name": "Bo", "approved_at": 1}}"#,
        )
        .unwrap();
        assert_eq!(
            f.store.list_approved(None),
            vec![ApprovedUser {
                platform: "slack".into(),
                user_id: "U1".into(),
                user_name: "Bo".into(),
            }]
        );
        assert!(f.store.is_approved("slack", "U1"));
    }

    #[test]
    fn code_reply_matches_upstream_text() {
        let reply = code_reply("telegram", "ABCD2345", "-p work ");
        assert!(reply.contains("Your pairing code: `ABCD2345` (valid for 1 hour)"));
        assert!(reply.contains("`hermes -p work pairing approve telegram ABCD2345`"));
    }
}
