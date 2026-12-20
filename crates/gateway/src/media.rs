//! Native media-delivery policy for gateway attachments.
//!
//! Ports the path-safety slice of upstream `gateway/platforms/base.py`
//! (`validate_media_delivery_path`) and `gateway/media_policy.py`: strict mode, the operator
//! allowlist, the system/home/profile credential denylist and the recency window. Remote sandbox
//! fetches, Docker path translation and connector download roots remain gaps.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use hermes_config::document as doc;
use serde_json::Value;

/// System prefixes where delivery is never allowed.
const DENIED_PREFIXES: [&str; 9] = [
    "/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/var/log", "/var/lib", "/var/run",
];
/// Credential/config directories under the user's home.
const DENIED_HOME_SUBPATHS: [&str; 9] = [
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".config",
    ".azure",
    ".gcloud",
    "Library/Keychains",
];
/// Credential stores at a Hermes home root, denied per path. Mirrors upstream
/// `_ROOT_CREDENTIAL_PATHS` (`gateway/platforms/base.py:780`): `HOME_ENV_FILES`, the google/anthropic
/// token files, `SECRET_CACHE_STORES` and `CREDENTIAL_STORE_DIRS`
/// (`hermes_cli/home_data_layout.py:36-49`), `webapp`, `sessions`, `browser-profile` and the
/// state/kanban SQLite stores with their WAL/SHM/journal sidecars.
const DENIED_PROFILE_PATHS: &[&str] = &[
    ".env",
    ".op.env",
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "auth/google_oauth.json",
    "webhook_subscriptions.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "webapp",
    "sessions",
    "browser-profile",
    "state.db",
    "state.db-wal",
    "state.db-shm",
    "state.db-journal",
    "kanban.db",
    "kanban.db-wal",
    "kanban.db-shm",
    "kanban.db-journal",
];
/// Cache subdirectories trusted unconditionally.
const CACHE_SUBDIRS: [&str; 6] = [
    "images",
    "audio",
    "videos",
    "documents",
    "screenshots",
    "generated",
];
const LEGACY_CACHE_DIRS: [&str; 5] = [
    "image_cache",
    "audio_cache",
    "video_cache",
    "document_cache",
    "browser_screenshots",
];
const DEFAULT_RECENT_SECONDS: f64 = 600.0;

/// The gateway's media-delivery policy for one profile.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaPolicy {
    pub strict: bool,
    pub allow_dirs: Vec<PathBuf>,
    pub trust_recent: bool,
    pub trust_recent_seconds: f64,
    profile: PathBuf,
    home: Option<PathBuf>,
}

impl MediaPolicy {
    /// Parse `gateway.strict`, `gateway.media_delivery_allow_dirs`,
    /// `gateway.trust_recent_files` and `gateway.trust_recent_files_seconds` from config.yaml.
    pub fn from_config(source: &str, profile: &Path) -> Self {
        let config = doc::merged_config(source).unwrap_or(Value::Null);
        let field = |name: &str| {
            doc::get_path(&config, &format!("gateway.{name}"))
                .ok()
                .flatten()
                .cloned()
        };
        // An unparseable value must read fail-safe: strict on, recent-file trust off. A missing
        // key keeps the documented default (strict off, trust recent on).
        let flag = |value: Option<&Value>, default: bool, fail_safe: bool| match value {
            None => default,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::String(text)) => {
                match text.trim().trim_matches('"').to_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => true,
                    "0" | "false" | "no" | "off" => false,
                    _ => fail_safe,
                }
            }
            _ => fail_safe,
        };
        let strict = flag(field("strict").as_ref(), false, true);
        let trust_recent = flag(field("trust_recent_files").as_ref(), true, false);
        let trust_recent_seconds = match field("trust_recent_files_seconds") {
            Some(Value::Number(number)) => number.as_f64().unwrap_or(DEFAULT_RECENT_SECONDS),
            Some(Value::String(text)) => text
                .trim()
                .parse::<f64>()
                .ok()
                .unwrap_or(DEFAULT_RECENT_SECONDS),
            _ => DEFAULT_RECENT_SECONDS,
        }
        .max(0.0);
        let allow_dirs = match field("media_delivery_allow_dirs") {
            Some(Value::String(text)) => split_allow_dirs(&text),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(expand_tilde)
                .collect(),
            _ => Vec::new(),
        };
        // Upstream reads these from env vars bridged from config; env wins (media_policy.py:93-140).
        let env_flag = |name: &str, current: bool, default: bool| match std::env::var(name) {
            Ok(value) if !value.is_empty() => flag(Some(&Value::String(value)), default, default),
            _ => current,
        };
        let strict = env_flag("HERMES_MEDIA_DELIVERY_STRICT", strict, false);
        let trust_recent = env_flag("HERMES_MEDIA_TRUST_RECENT_FILES", trust_recent, true);
        let trust_recent_seconds = std::env::var("HERMES_MEDIA_TRUST_RECENT_SECONDS")
            .ok()
            .and_then(|text| text.trim().parse::<f64>().ok())
            .map_or(trust_recent_seconds, |seconds| seconds.max(0.0));
        let mut allow_dirs = allow_dirs;
        if let Ok(text) = std::env::var("HERMES_MEDIA_ALLOW_DIRS")
            && !text.is_empty()
        {
            allow_dirs = split_allow_dirs(&text);
        }
        Self {
            strict,
            allow_dirs,
            trust_recent,
            trust_recent_seconds,
            profile: profile.to_owned(),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
        }
    }

    /// The cache roots trusted unconditionally (upstream `MEDIA_DELIVERY_SAFE_ROOTS` and
    /// `_profile_cache_roots`): the canonical cache layout and the legacy `*_cache` dirs.
    pub fn cache_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        for home in self.credential_homes() {
            roots.extend(
                CACHE_SUBDIRS
                    .iter()
                    .map(|subdir| home.join("cache").join(subdir)),
            );
            roots.extend(LEGACY_CACHE_DIRS.iter().map(|dir| home.join(dir)));
        }
        roots
    }

    /// Validate a model-emitted media path; returns the resolved path when delivery is allowed.
    pub fn validate(&self, raw: &str, now: f64) -> Option<PathBuf> {
        let expanded = expand_tilde(raw.trim());
        if !expanded.is_absolute() {
            return None;
        }
        let resolved = fs::canonicalize(&expanded).ok()?;
        if !resolved.is_file() {
            return None;
        }
        if is_project_env_basename(&resolved) {
            return None;
        }
        for root in self
            .cache_roots()
            .into_iter()
            .chain(self.allow_dirs.iter().cloned())
        {
            if let Ok(root) = fs::canonicalize(root)
                && path_is_within(&resolved, &root)
            {
                return Some(resolved);
            }
        }
        if self.denied(&resolved) {
            return None;
        }
        if !self.strict {
            return Some(resolved);
        }
        let window = if self.trust_recent {
            self.trust_recent_seconds
        } else {
            0.0
        };
        if window > 0.0 && recently_produced(&resolved, now, window) {
            return Some(resolved);
        }
        None
    }

    /// Every Hermes home whose credential stores are denied: the active profile, the shared root
    /// and every `<root>/profiles/*` (upstream `_credential_home_roots`, base.py:~830).
    fn credential_homes(&self) -> Vec<PathBuf> {
        let canonical = |root: &Path| fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let profile = canonical(&self.profile);
        let mut homes = vec![profile.clone()];
        let root = match profile.parent() {
            Some(parent)
                if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") =>
            {
                parent.parent().map(Path::to_path_buf)
            }
            _ => Some(profile.clone()),
        };
        if let Some(root) = root {
            homes.push(root.clone());
            if let Ok(entries) = fs::read_dir(root.join("profiles")) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        homes.push(canonical(&entry.path()));
                    }
                }
            }
        }
        homes.sort();
        homes.dedup();
        homes
    }

    /// Upstream `_media_delivery_denied_paths` + `_path_under_denied_prefix`.
    fn denied(&self, path: &Path) -> bool {
        let canonical = |root: &Path| fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let own_home = self.home.as_deref().map(canonical);
        let mut roots: Vec<PathBuf> = DENIED_PREFIXES.iter().map(PathBuf::from).collect();
        let mut account_homes: Vec<PathBuf> = self.home.iter().cloned().collect();
        let credential_homes = self.credential_homes();
        for home in &credential_homes {
            // `terminal.home_mode: profile` hands tool subprocesses `<home>/home` as HOME.
            account_homes.push(home.join("home"));
            roots.extend(
                DENIED_PROFILE_PATHS
                    .iter()
                    .map(|relative| home.join(relative)),
            );
        }
        for home in &account_homes {
            roots.extend(DENIED_HOME_SUBPATHS.iter().map(|sub| home.join(sub)));
        }
        for home in &credential_homes {
            if let Ok(boards) = fs::read_dir(home.join("kanban/boards")) {
                for board in boards.flatten().filter(|board| board.path().is_dir()) {
                    for name in [
                        "kanban.db",
                        "kanban.db-wal",
                        "kanban.db-shm",
                        "kanban.db-journal",
                    ] {
                        roots.push(board.path().join(name));
                    }
                }
            }
        }
        roots.into_iter().any(|root| {
            let root = canonical(&root);
            path_is_within(path, &root) && own_home.as_deref() != Some(root.as_path())
        })
    }
}

/// Upstream `_media_delivery_allowed_roots` (base.py:821): split on the platform path separator
/// (`std::env::split_paths`), then each chunk on `,`; keep absolute entries only.
fn split_allow_dirs(text: &str) -> Vec<PathBuf> {
    std::env::split_paths(text)
        .flat_map(|chunk| {
            chunk
                .to_string_lossy()
                .split(',')
                .map(|raw| expand_tilde(raw.trim()))
                .collect::<Vec<_>>()
        })
        .filter(|path| path.is_absolute())
        .collect()
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return std::env::var("HOME").map_or_else(|_| PathBuf::from(raw), PathBuf::from);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Project-local secret env files, judged on the resolved name.
fn is_project_env_basename(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let lowered = name.to_ascii_lowercase();
            lowered == ".env"
                || lowered == ".op.env"
                || lowered == ".envrc"
                || lowered.starts_with(".env.")
        })
        .unwrap_or(false)
}

fn recently_produced(path: &Path, now: f64, window: f64) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| now - elapsed.as_secs_f64() <= window)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn policy(profile: &Path, source: &str) -> MediaPolicy {
        MediaPolicy::from_config(source, profile)
    }

    fn now() -> f64 {
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    #[test]
    fn cache_files_and_operator_dirs_are_allowed() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let cache = profile.join("cache/images");
        fs::create_dir_all(&cache).unwrap();
        let image = cache.join("out.png");
        fs::write(&image, b"png").unwrap();
        let operator = temporary.path().join("operator");
        fs::create_dir_all(&operator).unwrap();
        let report = operator.join("report.pdf");
        fs::write(&report, b"pdf").unwrap();
        let policy = policy(
            profile,
            &format!(
                "gateway:\n  strict: true\n  media_delivery_allow_dirs: {}\n",
                operator.display()
            ),
        );
        assert!(policy.strict);
        assert_eq!(
            policy.validate(image.to_str().unwrap(), now()),
            Some(fs::canonicalize(&image).unwrap())
        );
        assert_eq!(
            policy.validate(report.to_str().unwrap(), now()),
            Some(fs::canonicalize(&report).unwrap())
        );
    }

    #[test]
    fn env_files_and_system_paths_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let env = profile.join(".env");
        fs::write(&env, b"KEY=x").unwrap();
        let policy = policy(profile, "");
        assert_eq!(policy.validate(env.to_str().unwrap(), now()), None);
        assert_eq!(policy.validate("/etc/passwd", now()), None);
    }

    #[test]
    fn home_credentials_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path().join("profile");
        let home = temporary.path().join("account-home");
        let ssh = home.join(".ssh");
        fs::create_dir_all(&ssh).unwrap();
        let candidate = ssh.join("id_rsa");
        fs::write(&candidate, b"secret").unwrap();
        let mut policy = policy(&profile, "");
        policy.home = Some(home);
        assert_eq!(
            policy.validate(candidate.to_str().unwrap(), now()),
            None,
            "home SSH credentials must be denied even outside strict mode"
        );
    }

    #[test]
    fn strict_mode_requires_recency_and_non_strict_allows_old_files() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let file = temporary.path().join("artifact.bin");
        fs::write(&file, b"data").unwrap();
        let strict = policy(profile, "gateway:\n  strict: true\n");
        assert_eq!(
            strict.validate(file.to_str().unwrap(), now()),
            Some(fs::canonicalize(&file).unwrap())
        );
        assert_eq!(
            strict.validate(file.to_str().unwrap(), now() + 10_000.0),
            None
        );
        let relaxed = policy(profile, "");
        assert_eq!(
            relaxed.validate(file.to_str().unwrap(), now() + 10_000.0),
            Some(fs::canonicalize(&file).unwrap())
        );
    }

    #[test]
    fn profile_credential_stores_are_denied() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let store = profile.join("sessions");
        fs::create_dir_all(&store).unwrap();
        let file = store.join("transcript.json");
        fs::write(&file, b"secret").unwrap();
        let policy = policy(profile, "");
        assert_eq!(policy.validate(file.to_str().unwrap(), now()), None);
    }

    #[test]
    fn other_profiles_and_new_credential_paths_are_denied() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("hermes");
        let own = root.join("profiles/work");
        let other = root.join("profiles/other");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(other.join("auth")).unwrap();
        let policy = policy(&own, "");
        for relative in [
            ".anthropic_oauth.json",
            "google_token.json",
            "auth/google_oauth.json",
            "webhook_subscriptions.json",
            "bws_cache.json",
            "op_cache.json",
            "photon-sidecar.json",
            "state.db-journal",
            "kanban.db-wal",
            "backend_migration/.env.bak",
            "browser-profile/Cookies",
            "home/.ssh/id_rsa",
        ] {
            for home in [&own, &other, &root] {
                let file = home.join(relative);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(&file, b"secret").unwrap();
                assert_eq!(
                    policy.validate(file.to_str().unwrap(), now()),
                    None,
                    "{file:?}"
                );
            }
        }
        let board = root.join("kanban/boards/b1");
        fs::create_dir_all(&board).unwrap();
        fs::write(board.join("kanban.db"), b"x").unwrap();
        assert_eq!(
            policy.validate(board.join("kanban.db").to_str().unwrap(), now()),
            None
        );
        let ok = own.join("notes.txt");
        fs::write(&ok, b"fine").unwrap();
        assert!(policy.validate(ok.to_str().unwrap(), now()).is_some());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_into_denied_roots_are_resolved_first() {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path().join("hermes");
        let own = root.join("profiles/work");
        let other = root.join("profiles/other");
        fs::create_dir_all(&own).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("auth.json"), b"secret").unwrap();
        let link = temporary.path().join("innocent.txt");
        std::os::unix::fs::symlink(other.join("auth.json"), &link).unwrap();
        let policy = policy(&own, "");
        assert_eq!(policy.validate(link.to_str().unwrap(), now()), None);
    }

    #[test]
    fn unknown_flag_values_parse_fail_safe() {
        let temporary = TempDir::new().unwrap();
        let profile = temporary.path();
        let file = profile.join("artifact.bin");
        fs::write(&file, b"data").unwrap();
        let policy = policy(
            profile,
            "gateway:\n  strict: enabled\n  trust_recent_files: maybe\n",
        );
        assert!(policy.strict);
        assert!(!policy.trust_recent);
        assert_eq!(policy.validate(file.to_str().unwrap(), now()), None);
    }
}
