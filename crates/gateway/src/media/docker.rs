//! Host path translation for container-absolute media paths in persistent Docker sandboxes.
//!
//! Ports the media-delivery slice of upstream `gateway/platforms/docker_media_paths.py` and
//! `BasePlatformAdapter._translate_docker_container_media_path`: configured `docker_volumes`,
//! auto-mounted Hermes cache dirs (`/root/.hermes/...`), per-profile persistent
//! `<sandbox>/docker/<candidate>/{workspace,home}` roots (profile, shared container, optional
//! workspace digest, default and legacy `session:<key>` fallbacks), and an optional mounted host
//! cwd. Longest container-prefix match wins; translated files must resolve inside the host root.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use hermes_config::terminal::TerminalConfig;
use sha2::{Digest, Sha256};

use hermes_exec::sanitize_task_id_for_path;

const POSIX_CACHE_SUBDIRS: [&str; 10] = [
    "cache/documents",
    "cache/images",
    "cache/audio",
    "cache/videos",
    "cache/screenshots",
    "cache/generated",
    "cache/web",
    "cache/delegation",
    "cache/spillover",
    "cache/pruned",
];
const POSIX_STAGING_SUBDIRS: [&str; 3] = ["images", "attachments", "composer-pastes"];

/// Parsed Docker terminal settings relevant to media path translation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DockerMediaPaths {
    /// Configured `host -> container` volume mounts (container POSIX prefixes).
    pub volumes: Vec<(PathBuf, String)>,
    /// Auto-mounted `/root/.hermes/cache|staging` host roots.
    pub cache_mounts: Vec<(PathBuf, String)>,
    pub persistent: bool,
    pub mount_cwd_to_workspace: bool,
    pub shared_container_key: String,
    pub sandbox_dir: PathBuf,
    /// `"default"` or `profile:<name>` container key.
    pub profile_key: String,
    pub terminal_cwd: Option<PathBuf>,
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

fn parse_volume_spec(spec: &str) -> Option<(PathBuf, String)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let search_start =
        if bytes.len() > 2 && bytes[1] == b':' && (bytes[2] == b'/' || bytes[2] == b'\\') {
            2
        } else {
            0
        };
    let relative = trimmed.get(search_start..)?.find(":/")?;
    let split = search_start + relative;
    let host_raw = &trimmed[..split];
    let rest = trimmed.get(split + 1..)?;
    let container_raw = rest.split(':').next()?.trim();
    if !container_raw.starts_with('/') {
        return None;
    }
    let expanded = expand_tilde(host_raw.trim());
    let host_text = expanded.to_string_lossy();
    let is_absolute = host_text.starts_with('/')
        || (host_text.len() > 2
            && host_text.as_bytes()[1] == b':'
            && matches!(host_text.as_bytes()[2], b'/' | b'\\'));
    if !is_absolute {
        return None;
    }
    let host = fs::canonicalize(&expanded).unwrap_or(expanded);
    let container = container_raw.trim_end_matches('/');
    let container = if container.is_empty() {
        "/".to_owned()
    } else {
        container.to_owned()
    };
    Some((host, container))
}

fn hermes_root(profile: &Path) -> PathBuf {
    if profile
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
    {
        return profile
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| profile.to_path_buf());
    }
    profile.to_path_buf()
}

fn profile_container_key(profile: &Path) -> String {
    let profile = fs::canonicalize(profile).unwrap_or_else(|_| profile.to_path_buf());
    if profile
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(name) = profile.file_name().and_then(|name| name.to_str())
        && !name.is_empty()
        && name != "default"
    {
        return format!("profile:{name}");
    }
    "default".to_owned()
}

fn workspace_key_for(cwd: &Path) -> String {
    let resolved = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let digest = Sha256::digest(resolved.to_string_lossy().as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_workspace_key(value: &str) -> bool {
    value.len() == 16
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

impl DockerMediaPaths {
    /// Parse `terminal.*` config/env and build translation roots for `profile`.
    pub fn from_config(source: &str, profile: &Path) -> Option<Self> {
        let config =
            TerminalConfig::parse_with_env(source, |name| std::env::var(name).ok()).ok()?;
        if !config.backend.trim().eq_ignore_ascii_case("docker") {
            return None;
        }
        let volumes = config
            .docker_volumes
            .iter()
            .filter_map(|spec| parse_volume_spec(spec))
            .collect();
        let root = hermes_root(profile);
        let sandbox_dir = std::env::var("TERMINAL_SANDBOX_DIR")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("sandboxes"));
        let mut cache_mounts = Vec::new();
        for subdir in POSIX_CACHE_SUBDIRS {
            let host = profile.join(subdir);
            let container = format!("/root/.hermes/{subdir}");
            cache_mounts.push((host, container));
        }
        for subdir in POSIX_STAGING_SUBDIRS {
            cache_mounts.push((profile.join(subdir), format!("/root/.hermes/{subdir}")));
        }
        let cwd = config.cwd.trim();
        let terminal_cwd = if cwd.is_empty() || cwd == "." {
            std::env::current_dir().ok()
        } else {
            let expanded = expand_tilde(cwd);
            let absolute = if expanded.is_absolute() {
                expanded
            } else {
                std::env::current_dir()
                    .map(|current| current.join(&expanded))
                    .unwrap_or(expanded)
            };
            fs::canonicalize(&absolute).ok().or(Some(absolute))
        };
        Some(Self {
            volumes,
            cache_mounts,
            persistent: config.container_persistent,
            mount_cwd_to_workspace: config.docker_mount_cwd_to_workspace,
            shared_container_key: config.docker_shared_container_key.trim().to_owned(),
            sandbox_dir,
            profile_key: profile_container_key(profile),
            terminal_cwd,
        })
    }

    /// Upstream `_docker_sandbox_dir_candidates`: shared / workspace / profile / default / legacy.
    pub fn sandbox_dir_candidates(&self, session_key: &str, workspace_key: &str) -> Vec<String> {
        let mut candidates = Vec::new();
        if !self.shared_container_key.is_empty() {
            candidates.push(sanitize_task_id_for_path(&format!(
                "shared:{}",
                self.shared_container_key
            )));
        } else if is_workspace_key(workspace_key) && self.mount_cwd_to_workspace {
            candidates.push(sanitize_task_id_for_path(&format!(
                "{}:ws:{workspace_key}",
                self.profile_key
            )));
        }
        if self.profile_key != "default" {
            candidates.push(sanitize_task_id_for_path(&self.profile_key));
        }
        candidates.push("default".to_owned());
        if !session_key.is_empty() {
            candidates.push(sanitize_task_id_for_path(&format!("session:{session_key}")));
        }
        let mut seen = HashSet::new();
        candidates.retain(|candidate| seen.insert(candidate.clone()));
        candidates
    }

    fn mounted_workspace_cwd(&self) -> Vec<PathBuf> {
        let Some(cwd) = self.terminal_cwd.as_ref() else {
            return Vec::new();
        };
        if cwd.is_dir() {
            vec![fs::canonicalize(cwd).unwrap_or_else(|_| cwd.clone())]
        } else {
            Vec::new()
        }
    }

    fn workspace_host_roots(
        &self,
        session_key: &str,
        workspace_key: &str,
        workspace_cwd: &str,
    ) -> Vec<PathBuf> {
        if !self.persistent {
            return Vec::new();
        }
        let mut roots = Vec::new();
        if self.mount_cwd_to_workspace {
            if !is_workspace_key(workspace_key) {
                // No workspace digest: MEDIA delivery stays cwd-only, mirroring upstream.
                return self.mounted_workspace_cwd();
            }
            if !self.shared_container_key.is_empty() {
                roots.extend(self.mounted_workspace_cwd());
            } else if !workspace_cwd.trim().is_empty() {
                let cwd = Path::new(workspace_cwd.trim());
                if cwd.is_dir() && cwd.is_absolute() && workspace_key_for(cwd) == workspace_key {
                    roots.push(fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()));
                }
            }
        }
        for candidate in self.sandbox_dir_candidates(session_key, workspace_key) {
            let root = self
                .sandbox_dir
                .join("docker")
                .join(candidate)
                .join("workspace");
            if root.is_dir() {
                let canonical = fs::canonicalize(&root).unwrap_or(root);
                if !roots.contains(&canonical) {
                    roots.push(canonical);
                }
            }
        }
        roots
    }

    fn home_host_roots(&self, session_key: &str, workspace_key: &str) -> Vec<PathBuf> {
        if !self.persistent {
            return Vec::new();
        }
        self.sandbox_dir_candidates(session_key, workspace_key)
            .into_iter()
            .filter_map(|candidate| {
                let root = self.sandbox_dir.join("docker").join(candidate).join("home");
                root.is_dir()
                    .then(|| fs::canonicalize(&root).unwrap_or(root))
            })
            .collect()
    }

    /// Translate a container-absolute POSIX path to an existing host media file, or `None`.
    pub fn translate(
        &self,
        container_path: &str,
        session_key: &str,
        workspace_key: &str,
        workspace_cwd: &str,
    ) -> Option<PathBuf> {
        let raw = container_path.trim();
        if !raw.starts_with('/') || raw.contains('\0') {
            return None;
        }
        let candidate = if raw.len() > 1 {
            raw.trim_end_matches('/').to_owned()
        } else {
            "/".to_owned()
        };
        let mut mounts = self.volumes.clone();
        mounts.extend(self.cache_mounts.iter().cloned());
        let has_mount = |mounts: &[(PathBuf, String)], path: &str| {
            mounts.iter().any(|(_, container)| {
                let normalized = container.trim_end_matches('/');
                normalized == path
            })
        };
        if !has_mount(&mounts, "/workspace") {
            for root in self.workspace_host_roots(session_key, workspace_key, workspace_cwd) {
                mounts.push((root, "/workspace".to_owned()));
            }
        }
        // The container's /root/.hermes tree is its credential surface unless explicitly covered
        // by a cache mount above; never translate the rest through the home mount.
        let skip_home = has_mount(&mounts, "/root") || candidate.starts_with("/root/.hermes");
        if !skip_home {
            for root in self.home_host_roots(session_key, workspace_key) {
                mounts.push((root, "/root".to_owned()));
            }
        }
        if mounts.is_empty() {
            return None;
        }
        let mut matched: Vec<(usize, PathBuf, String)> = mounts
            .into_iter()
            .filter_map(|(host_root, container_root)| {
                let prefix = container_root.trim_end_matches('/');
                let prefix = if prefix.is_empty() { "/" } else { prefix };
                (candidate == prefix
                    || (prefix == "/" && candidate.starts_with('/'))
                    || candidate.starts_with(&format!("{prefix}/")))
                .then_some((prefix.len(), host_root, prefix.to_owned()))
            })
            .collect();
        matched.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        for (_, host_root, prefix) in matched {
            let relative = if candidate == prefix {
                ""
            } else {
                candidate
                    .strip_prefix(&prefix)
                    .map(|rest| rest.trim_start_matches('/'))
                    .unwrap_or("")
            };
            let target = if relative.is_empty() {
                host_root.clone()
            } else {
                let mut path = host_root.clone();
                for component in relative.split('/').filter(|part| !part.is_empty()) {
                    path.push(component);
                }
                path
            };
            let Ok(resolved) = fs::canonicalize(&target) else {
                continue;
            };
            let canonical_root = fs::canonicalize(&host_root).unwrap_or_else(|_| host_root.clone());
            if resolved == canonical_root || resolved.starts_with(&canonical_root) {
                return Some(resolved);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"data").unwrap();
    }

    #[test]
    fn volume_specs_parse_posix_and_windows_host_paths() {
        assert_eq!(
            parse_volume_spec("/host/data:/workspace:ro"),
            Some((PathBuf::from("/host/data"), "/workspace".to_owned()))
        );
        assert_eq!(
            parse_volume_spec("/host/data:/output/"),
            Some((PathBuf::from("/host/data"), "/output".to_owned()))
        );
        assert!(parse_volume_spec("named:/workspace").is_none());
        assert!(parse_volume_spec("/host/data:relative").is_none());
        assert!(
            parse_volume_spec("/host/data:/workspace:ro:bad")
                == Some((PathBuf::from("/host/data"), "/workspace".to_owned()))
        );
        assert_eq!(
            parse_volume_spec("C:/data:/workspace:ro"),
            Some((PathBuf::from("C:/data"), "/workspace".to_owned()))
        );
    }

    fn base_paths(root: &Path) -> DockerMediaPaths {
        let sandbox = root.join("sandboxes");
        let profile = root.join("profile");
        DockerMediaPaths {
            volumes: Vec::new(),
            cache_mounts: vec![(
                profile.join("cache/images"),
                "/root/.hermes/cache/images".to_owned(),
            )],
            persistent: true,
            mount_cwd_to_workspace: false,
            shared_container_key: String::new(),
            sandbox_dir: sandbox,
            profile_key: "default".to_owned(),
            terminal_cwd: None,
        }
    }

    #[test]
    fn configured_volumes_and_cache_mounts_translate_with_longest_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let host_ws = root.join("host-ws");
        let host_nested = root.join("host-nested");
        let shot = host_ws.join("shot.png");
        let nested = host_nested.join("file.png");
        write_file(&shot);
        write_file(&nested);
        let mut paths = base_paths(root);
        paths.volumes = vec![
            (fs::canonicalize(&host_ws).unwrap(), "/workspace".to_owned()),
            (
                fs::canonicalize(&host_nested).unwrap(),
                "/data/nested".to_owned(),
            ),
        ];
        assert_eq!(
            paths.translate("/workspace/shot.png", "", "", ""),
            Some(fs::canonicalize(&shot).unwrap())
        );
        assert_eq!(paths.translate("/workspace/missing.png", "", "", ""), None);
        // A configured /workspace mount suppresses the synthetic sandbox fallback.
        let fallback = paths.sandbox_dir.join("docker/default/workspace/other.png");
        write_file(&fallback);
        assert_eq!(paths.translate("/workspace/other.png", "", "", ""), None);
        // Longest prefix wins.
        let nested_mount = paths
            .volumes
            .iter()
            .find(|(_, container)| container == "/data/nested")
            .unwrap()
            .0
            .clone();
        assert_eq!(
            paths.translate("/data/nested/file.png", "", "", ""),
            Some(nested_mount.join("file.png"))
        );

        let cache_file = root.join("profile/cache/images/cached.png");
        write_file(&cache_file);
        assert_eq!(
            paths.translate("/root/.hermes/cache/images/cached.png", "", "", ""),
            Some(fs::canonicalize(&cache_file).unwrap())
        );
    }

    #[test]
    fn persistent_workspace_home_and_profile_sandboxes_translate_and_hide_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let profile = root.join("profiles/work");
        fs::create_dir_all(&profile).unwrap();
        let source = "terminal:\n  backend: docker\n  container_persistent: true\n";
        let paths = DockerMediaPaths::from_config(source, &profile).unwrap();
        assert_eq!(paths.profile_key, "profile:work");
        let profile_key = sanitize_task_id_for_path("profile:work");
        let ws = paths
            .sandbox_dir
            .join("docker")
            .join(&profile_key)
            .join("workspace");
        let home = paths
            .sandbox_dir
            .join("docker")
            .join(&profile_key)
            .join("home");
        let workspace_file = ws.join("out.png");
        write_file(&workspace_file);
        let home_file = home.join("out.png");
        write_file(&home_file);
        assert_eq!(
            paths.translate("/workspace/out.png", "", "", ""),
            Some(fs::canonicalize(&workspace_file).unwrap())
        );
        assert_eq!(
            paths.translate("/root/out.png", "", "", ""),
            Some(fs::canonicalize(&home_file).unwrap())
        );
        // The secret surface inside the home mount stays untranslated even when the file exists.
        let secret = home.join(".hermes/auth.json");
        write_file(&secret);
        assert_eq!(paths.translate("/root/.hermes/auth.json", "", "", ""), None);
        // Default sandbox fallback + legacy session sandbox still resolve.
        let default_ws = paths
            .sandbox_dir
            .join("docker/default/workspace/default.png");
        write_file(&default_ws);
        assert_eq!(
            paths.translate("/workspace/default.png", "", "", ""),
            Some(fs::canonicalize(&default_ws).unwrap())
        );
        let session = "agent:main:telegram:dm:1";
        let legacy = paths
            .sandbox_dir
            .join("docker")
            .join(sanitize_task_id_for_path(&format!("session:{session}")))
            .join("workspace/old.png");
        write_file(&legacy);
        assert_eq!(
            paths.translate("/workspace/old.png", session, "", ""),
            Some(fs::canonicalize(&legacy).unwrap())
        );
        // Traversal cannot escape the host root.
        assert_eq!(
            paths.translate("/workspace/../escape.png", "", "", ""),
            None
        );

        // Non-persistent Docker has no synthetic sandbox mounts.
        let non_persistent = DockerMediaPaths::from_config(
            "terminal:\n  backend: docker\n  container_persistent: false\n",
            &profile,
        )
        .unwrap();
        assert_eq!(
            non_persistent.translate("/workspace/out.png", "", "", ""),
            None
        );
    }

    #[test]
    fn cwd_and_shared_container_mounts_use_profile_workspace_key() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cwd = root.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let artifact = cwd.join("chart.png");
        write_file(&artifact);
        let mut paths = base_paths(root);
        paths.mount_cwd_to_workspace = true;
        paths.terminal_cwd = Some(fs::canonicalize(&cwd).unwrap());
        // Without a workspace digest the cwd mount is the only /workspace candidate.
        assert_eq!(
            paths.translate("/workspace/chart.png", "", "", ""),
            Some(fs::canonicalize(&artifact).unwrap())
        );
        // A digest-bound workspace uses the supplied cwd only when its digest matches.
        let digest = workspace_key_for(&cwd);
        let shared = paths
            .sandbox_dir
            .join("docker")
            .join(sanitize_task_id_for_path(&format!("default:ws:{digest}")));
        let shared_file = shared.join("workspace/shared.png");
        write_file(&shared_file);
        assert_eq!(
            paths.translate("/workspace/shared.png", "", &digest, &cwd.to_string_lossy()),
            Some(fs::canonicalize(&shared_file).unwrap())
        );
        assert_eq!(
            paths.translate(
                "/workspace/chart.png",
                "",
                "ffffffffffffffff",
                &cwd.to_string_lossy()
            ),
            None
        );
        paths.shared_container_key = "team/box".to_owned();
        assert_eq!(
            paths.translate("/workspace/chart.png", "", &digest, ""),
            Some(fs::canonicalize(&artifact).unwrap())
        );
        assert_eq!(
            paths.sandbox_dir_candidates("", &digest)[0],
            sanitize_task_id_for_path("shared:team/box")
        );
    }
}
