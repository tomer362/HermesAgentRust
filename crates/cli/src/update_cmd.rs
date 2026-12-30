//! `hermes update` — bounded self-update metadata, checksum and artifact verification surface.
//!
//! Upstream `hermes_cli/update_cmd.py` updates a git source checkout and fleet services. This
//! port provides the reviewable verification slice: injectable offline/HTTP metadata, platform
//! artifact selection, SHA-256/size validation, `--check`/`--plan`/`--verify` read-only modes,
//! and an atomic confirmed replacement with a pre-update backup. Post-update hooks run config
//! migration, NeMo Relay migration, per-home state.db emergency snapshots/guards, Windows
//! launcher/User-PATH repair and the gateway service restart. Destructive replacement never
//! happens without `--yes` or a typed `yes` confirmation.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::json;

use crate::backup_archive::{atomic_write, safe_relative_path, sha256_hex};

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct UpdateArgs {
    pub state_root: PathBuf,
    pub check: bool,
    pub plan: bool,
    pub yes: bool,
    pub dry_run: bool,
    pub metadata: Option<String>,
    pub channel: Option<String>,
    pub artifact: Option<PathBuf>,
    pub install_dir: Option<PathBuf>,
    pub platform: Option<String>,
    pub verify: bool,
    pub repair: bool,
    pub force: bool,
    pub no_backup: bool,
    pub json: bool,
}

/// Upstream `_PRE_UPDATE_SNAPSHOT_KEEP` / `_PRE_UPDATE_SNAPSHOT_MAX_FILE_SIZE`.
const PRE_UPDATE_SNAPSHOT_KEEP: usize = 1;
const PRE_UPDATE_SNAPSHOT_MAX_FILE_SIZE: u64 = 1 << 30;

fn profile_homes_for_backup(state_root: &Path) -> Vec<(String, PathBuf)> {
    let profiles_dir = state_root.join("profiles");
    let Ok(entries) = fs::read_dir(&profiles_dir) else {
        return Vec::new();
    };
    let mut homes: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let home = entry.path();
            (home.join("config.yaml").is_file()
                || home.join(".env").is_file()
                || home.join("state.db").is_file())
            .then_some((name, home))
        })
        .collect();
    homes.sort();
    homes
}

struct PreUpdateBackups {
    /// `(label, home, this-update emergency state.db snapshot)`.
    homes: Vec<(String, PathBuf, Option<PathBuf>)>,
}

fn create_pre_update_snapshots(state_root: &Path) -> PreUpdateBackups {
    let mut backups = PreUpdateBackups { homes: Vec::new() };
    if !state_root.is_dir() {
        return backups;
    }
    match crate::backup_cmd::create_quick_snapshot(
        state_root,
        Some("pre-update"),
        Some(PRE_UPDATE_SNAPSHOT_KEEP),
        Some(PRE_UPDATE_SNAPSHOT_MAX_FILE_SIZE),
    ) {
        Ok(Some(id)) => println!("\u{25c6} Pre-update snapshot: {id}"),
        Ok(None) => {}
        Err(error) => println!("  \u{26a0} Could not create pre-update snapshot: {error:#}"),
    }
    let profiles = profile_homes_for_backup(state_root);
    let mut snapshots = Vec::new();
    for (name, home) in &profiles {
        match crate::backup_cmd::create_quick_snapshot(
            home,
            Some("pre-update"),
            Some(PRE_UPDATE_SNAPSHOT_KEEP),
            Some(PRE_UPDATE_SNAPSHOT_MAX_FILE_SIZE),
        ) {
            Ok(Some(id)) => snapshots.push(format!("{name}={id}")),
            Ok(None) => {}
            Err(error) => {
                println!(
                    "  \u{26a0} Could not create pre-update snapshot for profile '{name}': {error:#}"
                );
            }
        }
    }
    if !snapshots.is_empty() {
        snapshots.sort();
        println!(
            "\u{25c6} Sibling profile snapshot(s): {}",
            snapshots.join(", ")
        );
    }
    let mut homes = vec![("default home".to_owned(), state_root.to_path_buf())];
    homes.extend(
        profiles
            .into_iter()
            .map(|(name, home)| (format!("profile {name}"), home)),
    );
    for (label, home) in homes {
        let snapshot = match crate::update_state_db::create_pre_update_emergency_snapshot(&home) {
            Ok(snapshot) => {
                if let Some(path) = &snapshot {
                    println!(
                        "\u{25c6} Pre-update state.db backup ({label}): {}",
                        path.display()
                    );
                }
                snapshot
            }
            Err(error) => {
                println!(
                    "  \u{26a0} Could not create pre-update state.db backup for {label}: {error:#}"
                );
                None
            }
        };
        backups.homes.push((label, home, snapshot));
    }
    backups
}

fn migrate_profile_configs(state_root: &Path) {
    if !state_root.is_dir() {
        return;
    }
    let mut homes = vec![state_root.to_path_buf()];
    if let Ok(entries) = fs::read_dir(state_root.join("profiles")) {
        let mut named: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .filter(|home| home.join("config.yaml").is_file())
            .collect();
        named.sort();
        homes.extend(named);
    }
    for home in homes {
        if !home.join("config.yaml").is_file() {
            continue;
        }
        match crate::config_cmd::migrate_for_update(&home) {
            Ok(true) => println!("  \u{2713} Configuration migrated for {}", home.display()),
            Ok(false) => {}
            Err(error) => println!(
                "  \u{26a0} Config migration failed for {}: {error:#}",
                home.display()
            ),
        }
    }
}

fn guard_state_databases(state_root: &Path, backups: Option<&PreUpdateBackups>) {
    let homes: Vec<(String, PathBuf, Option<PathBuf>)> = match backups {
        Some(backups) => backups.homes.clone(),
        None => {
            let mut homes = Vec::new();
            if state_root.is_dir() {
                homes.push(("default home".to_owned(), state_root.to_path_buf(), None));
                for (name, home) in profile_homes_for_backup(state_root) {
                    homes.push((format!("profile {name}"), home, None));
                }
            }
            homes
        }
    };
    for (label, home, snapshot) in homes {
        crate::update_state_db::guard_state_db(&label, &home, snapshot.as_deref());
    }
}

fn run_post_update_hooks(state_root: &Path, backups: Option<&PreUpdateBackups>, executable: &Path) {
    migrate_profile_configs(state_root);
    if state_root.is_dir() {
        let homes = crate::migrate_relay::profile_homes(state_root);
        if let Ok(results) = crate::migrate_relay::migrate_homes(&homes)
            && results
                .iter()
                .any(crate::migrate_relay::RelayMigrationResult::migrated)
        {
            crate::migrate_relay::print_report(&results);
        }
    }
    guard_state_databases(state_root, backups);
    let platform = crate::gateway_service::paths::TargetOs::detect();
    let report = crate::windows_env::repair_windows_update(
        state_root,
        executable,
        platform,
        &crate::windows_env::RegExeStore,
    );
    for path in &report.launchers_written {
        println!("  \u{2713} Restored Windows launcher {}", path.display());
    }
    if report.path_updated {
        println!(
            "  \u{2713} Windows User PATH repaired for {}",
            state_root.join("bin").display()
        );
    }
    for warning in &report.warnings {
        println!("  \u{26a0} {warning}");
    }
    crate::gateway_service::restart_after_update(state_root);
}

#[derive(Clone, Debug, Deserialize)]
struct UpdateArtifact {
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default, alias = "local_path")]
    path: Option<String>,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default, alias = "name")]
    filename: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct UpdateMetadata {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    artifacts: Vec<UpdateArtifact>,
    #[serde(default)]
    artifact: Option<UpdateArtifact>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    filename: Option<String>,
}

impl UpdateMetadata {
    fn version(&self) -> Result<String> {
        self.version
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_owned)
            .context("update metadata is missing a version")
    }

    fn all_artifacts(&self) -> Vec<UpdateArtifact> {
        if !self.artifacts.is_empty() {
            return self.artifacts.clone();
        }
        if let Some(artifact) = &self.artifact {
            return vec![artifact.clone()];
        }
        if self
            .sha256
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || self.url.is_some()
            || self.path.is_some()
        {
            return vec![UpdateArtifact {
                platform: None,
                url: self.url.clone(),
                path: self.path.clone(),
                sha256: self.sha256.clone().unwrap_or_default(),
                size: self.size,
                target: self.target.clone(),
                filename: self.filename.clone(),
            }];
        }
        Vec::new()
    }
}

fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn requested_platform(argument: Option<&str>) -> String {
    argument
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(current_platform)
}

async fn load_metadata(source: &str) -> Result<UpdateMetadata> {
    let text = if source.starts_with("http://") || source.starts_with("https://") {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .context("build HTTP client")?;
        let response = client
            .get(source)
            .send()
            .await
            .with_context(|| format!("fetch update metadata from {source}"))?;
        if !response.status().is_success() {
            bail!(
                "update metadata request failed with HTTP {}",
                response.status().as_u16()
            );
        }
        response
            .text()
            .await
            .context("read update metadata response")?
    } else {
        fs::read_to_string(source).with_context(|| format!("read update metadata from {source}"))?
    };
    serde_json::from_str(&text).context("update metadata is not valid JSON")
}

fn select_artifact(metadata: &UpdateMetadata, platform: &str) -> Result<UpdateArtifact> {
    let artifacts = metadata.all_artifacts();
    if artifacts.is_empty() {
        bail!("update metadata does not list any artifacts");
    }
    artifacts
        .into_iter()
        .find(|artifact| match artifact.platform.as_deref() {
            None => true,
            Some(value) => {
                let value = value.trim();
                value.eq_ignore_ascii_case(platform)
                    || value == "*"
                    || value.eq_ignore_ascii_case("any")
                    || value.eq_ignore_ascii_case("all")
            }
        })
        .with_context(|| format!("update metadata has no artifact for platform {platform}"))
}

fn target_name(artifact: &UpdateArtifact) -> Result<String> {
    let raw = artifact
        .target
        .as_deref()
        .or(artifact.filename.as_deref())
        .map(str::to_owned)
        .or_else(|| {
            artifact
                .url
                .as_deref()
                .or(artifact.path.as_deref())
                .map(|source| {
                    let without_query = source
                        .split(['?', '#'])
                        .next()
                        .unwrap_or(source)
                        .trim_end_matches('/');
                    without_query
                        .rsplit('/')
                        .next()
                        .unwrap_or("hermes")
                        .to_owned()
                })
        })
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "hermes".to_owned());
    let trimmed = raw.trim();
    let relative = safe_relative_path(trimmed)
        .with_context(|| format!("update artifact has an unsafe target name {trimmed:?}"))?;
    if relative.components().count() != 1
        || !matches!(relative.components().next(), Some(Component::Normal(_)))
    {
        bail!("update artifact target must be a single file name: {trimmed:?}");
    }
    Ok(trimmed.to_owned())
}

fn validate_artifact(bytes: &[u8], artifact: &UpdateArtifact) -> Result<String> {
    let expected = artifact.sha256.trim();
    if expected.is_empty() {
        bail!("update artifact metadata does not provide a sha256 checksum");
    }
    if let Some(size) = artifact.size
        && bytes.len() as u64 != size
    {
        bail!(
            "update artifact size mismatch: expected {size} bytes, got {}",
            bytes.len()
        );
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("update artifact checksum mismatch: expected {expected}, got {actual}");
    }
    Ok(actual)
}

async fn load_artifact(artifact: &UpdateArtifact, override_path: Option<&Path>) -> Result<Vec<u8>> {
    if let Some(path) = override_path {
        return fs::read(path).with_context(|| format!("read artifact {}", path.display()));
    }
    if let Some(path) = artifact
        .path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        if path.starts_with("http://") || path.starts_with("https://") {
            return fetch_url(path).await;
        }
        return fs::read(path).with_context(|| format!("read artifact {path}"));
    }
    if let Some(url) = artifact
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        if url.starts_with("http://") || url.starts_with("https://") {
            return fetch_url(url).await;
        }
        return fs::read(url).with_context(|| format!("read artifact {url}"));
    }
    bail!("update artifact has neither a url nor a local path");
}

async fn fetch_url(url: &str) -> Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .context("build HTTP client")?;
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("fetch update artifact from {url}"))?;
    if !response.status().is_success() {
        bail!(
            "update artifact request failed with HTTP {}",
            response.status().as_u16()
        );
    }
    let bytes = response
        .bytes()
        .await
        .context("read update artifact response")?;
    Ok(bytes.to_vec())
}

fn parse_version(version: &str) -> Vec<u64> {
    version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['.', '-', '+'])
        .map_while(|part| part.parse::<u64>().ok())
        .collect()
}

fn is_newer(candidate: &str, current: &str) -> bool {
    let candidate = parse_version(candidate);
    let current = parse_version(current);
    let length = candidate.len().max(current.len());
    for index in 0..length {
        let left = candidate.get(index).copied().unwrap_or(0);
        let right = current.get(index).copied().unwrap_or(0);
        if left != right {
            return left > right;
        }
    }
    false
}

fn resolve_install_dir(argument: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = argument {
        return Ok(dir);
    }
    let executable = std::env::current_exe().context("locate current executable")?;
    executable
        .parent()
        .map(Path::to_path_buf)
        .context("current executable has no parent directory")
}

fn prompt_confirmation(prompt: &str) -> Option<bool> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    match io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => {
            println!();
            None
        }
        Ok(_) => Some(line.trim().eq_ignore_ascii_case("yes")),
    }
}

fn backup_path_for(target: &Path) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
    let base = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("hermes");
    let candidate = target.with_file_name(format!("{base}.pre-update-{stamp}.bak"));
    if !candidate.exists() {
        return candidate;
    }
    for suffix in 2..10_000 {
        let candidate = target.with_file_name(format!("{base}.pre-update-{stamp}-{suffix}.bak"));
        if !candidate.exists() {
            return candidate;
        }
    }
    candidate
}

fn print_plan(
    current: &str,
    version: &str,
    metadata: &UpdateMetadata,
    artifact: &UpdateArtifact,
    target: &Path,
    platform: &str,
) {
    println!("Update plan:");
    println!("  Current version: {current}");
    println!("  Available version: {version}");
    if let Some(channel) = metadata.channel.as_deref() {
        println!("  Channel: {channel}");
    }
    println!("  Platform: {platform}");
    let source = artifact
        .url
        .as_deref()
        .or(artifact.path.as_deref())
        .unwrap_or("(provided with --artifact)");
    println!("  Artifact: {source}");
    println!("  Target: {}", target.display());
    println!("  Checksum (sha256): {}", artifact.sha256.trim());
    if let Some(size) = artifact.size {
        println!("  Size: {size} bytes");
    }
    if let Some(notes) = metadata
        .notes
        .as_deref()
        .map(str::trim)
        .filter(|notes| !notes.is_empty())
    {
        println!("  Notes: {notes}");
    }
}

fn target_matches(target: &Path, artifact: &UpdateArtifact) -> Result<bool> {
    let expected = artifact.sha256.trim();
    if expected.is_empty() {
        bail!("update artifact metadata does not provide a sha256 checksum");
    }
    if !target.is_file() {
        return Ok(false);
    }
    let bytes = fs::read(target)
        .with_context(|| format!("read installed artifact {}", target.display()))?;
    Ok(sha256_hex(&bytes).eq_ignore_ascii_case(expected))
}

pub async fn run(args: UpdateArgs) -> Result<i32> {
    let install_dir_for_admission = resolve_install_dir(args.install_dir.clone())?;
    let managed_system = if args.state_root.as_os_str().is_empty() {
        None
    } else {
        hermes_config::managed::managed_system_for(&args.state_root)
    };
    if let Some(refusal) = crate::update_git::evaluate_update_admission(
        &install_dir_for_admission,
        (!args.state_root.as_os_str().is_empty()).then_some(args.state_root.as_path()),
        managed_system.as_deref(),
    ) {
        if args.json {
            println!(
                "{}",
                json!({
                    "ok": false,
                    "code": refusal.code,
                    "message": refusal.message,
                    "update_command": refusal.update_command,
                })
            );
        } else {
            println!("{}", refusal.message);
        }
        return Ok(2);
    }
    let source = args
        .metadata
        .clone()
        .or_else(|| std::env::var("HERMES_UPDATE_METADATA_URL").ok().filter(|value| !value.trim().is_empty()))
        .context(
            "no update metadata source configured; pass --metadata URL-or-file or set HERMES_UPDATE_METADATA_URL",
        )?;
    let metadata = load_metadata(&source).await?;
    if let (Some(requested), Some(metadata_channel)) =
        (args.channel.as_deref(), metadata.channel.as_deref())
        && !requested.eq_ignore_ascii_case(metadata_channel)
    {
        bail!("update metadata is for channel {metadata_channel:?}, not {requested:?}");
    }
    let version = metadata.version()?;
    let platform = requested_platform(args.platform.as_deref());
    let update_available = is_newer(&version, CURRENT_VERSION);

    if args.check {
        if args.json {
            println!(
                "{}",
                json!({
                    "current_version": CURRENT_VERSION,
                    "latest_version": version,
                    "update_available": update_available,
                    "channel": metadata.channel,
                    "notes": metadata.notes,
                })
            );
        } else if update_available {
            println!("Update available: {CURRENT_VERSION} -> {version}");
            if let Some(notes) = metadata
                .notes
                .as_deref()
                .map(str::trim)
                .filter(|notes| !notes.is_empty())
            {
                println!("Notes: {notes}");
            }
        } else {
            println!("Already up to date ({CURRENT_VERSION}).");
        }
        return Ok(0);
    }

    let artifact = select_artifact(&metadata, &platform)?;
    let target_file_name = target_name(&artifact)?;
    let install_dir = resolve_install_dir(args.install_dir.clone())?;
    let target = install_dir.join(&target_file_name);

    if args.verify {
        let valid = target_matches(&target, &artifact)?;
        if args.json {
            println!(
                "{}",
                json!({
                    "ok": valid,
                    "target": target.display().to_string(),
                    "version": version,
                    "sha256": artifact.sha256.trim(),
                })
            );
        } else if valid {
            println!(
                "Installed artifact verified: {} (sha256 {})",
                target.display(),
                artifact.sha256.trim()
            );
        } else {
            println!(
                "Verification failed: {} is missing or does not match sha256 {}",
                target.display(),
                artifact.sha256.trim()
            );
        }
        return Ok(if valid { 0 } else { 1 });
    }

    if args.plan {
        print_plan(
            CURRENT_VERSION,
            &version,
            &metadata,
            &artifact,
            &target,
            &platform,
        );
        println!("No changes made.");
        return Ok(0);
    }

    if !args.repair && !args.force && !update_available {
        println!("Already up to date ({CURRENT_VERSION}).");
        return Ok(0);
    }

    if args.repair {
        if target_matches(&target, &artifact)? {
            println!("Installation is already valid: {}", target.display());
            return Ok(0);
        }
        println!(
            "Installation at {} is missing or does not match the expected checksum; repair required.",
            target.display()
        );
    }

    if args.dry_run {
        print_plan(
            CURRENT_VERSION,
            &version,
            &metadata,
            &artifact,
            &target,
            &platform,
        );
        println!("Dry run: no changes made.");
        return Ok(0);
    }

    if target.exists() && !args.yes {
        let Some(confirmed) = prompt_confirmation(&format!(
            "This will replace {}. Type 'yes' to confirm: ",
            target.display()
        )) else {
            println!("Update cancelled.");
            return Ok(1);
        };
        if !confirmed {
            println!("Update cancelled.");
            return Ok(0);
        }
    }

    let bytes = load_artifact(&artifact, args.artifact.as_deref()).await?;
    let digest = validate_artifact(&bytes, &artifact)?;
    let backups = if !args.no_backup {
        Some(create_pre_update_snapshots(&args.state_root))
    } else {
        None
    };
    fs::create_dir_all(&install_dir)
        .with_context(|| format!("create install directory {}", install_dir.display()))?;
    #[cfg(unix)]
    let existing_mode = fs::metadata(&target).ok().map(|metadata| {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o7777
    });
    #[cfg(not(unix))]
    let existing_mode: Option<u32> = None;
    let backup = if target.exists() && !args.no_backup {
        let backup = backup_path_for(&target);
        fs::copy(&target, &backup)
            .with_context(|| format!("back up {} to {}", target.display(), backup.display()))?;
        Some(backup)
    } else {
        None
    };
    let mode = existing_mode.map(|mode| mode & !0o6000).unwrap_or(0o755);
    let staged = atomic_write(&target, &bytes, Some(mode));
    if let Err(error) = staged {
        if let Some(backup) = backup.as_deref() {
            let _ = fs::copy(backup, &target);
        }
        return Err(error.context(format!(
            "update failed while publishing {}; existing file left intact",
            target.display()
        )));
    }
    if args.repair {
        println!(
            "Repaired {} to version {version} (sha256 {digest})",
            target.display()
        );
    } else {
        println!(
            "Updated {} to version {version} (sha256 {digest})",
            target.display()
        );
    }
    if let Some(backup) = backup {
        println!("Backup: {}", backup.display());
    }
    run_post_update_hooks(&args.state_root, backups.as_ref(), &target);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_handles_v_prefix_and_segments() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v0.1.1", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        assert!(is_newer("1.0", "0.9.9"));
    }

    #[test]
    fn target_names_reject_traversal() {
        let artifact = UpdateArtifact {
            platform: None,
            url: None,
            path: None,
            sha256: String::new(),
            size: None,
            target: Some("../hermes".to_owned()),
            filename: None,
        };
        assert!(target_name(&artifact).is_err());
        let artifact = UpdateArtifact {
            target: Some("hermes".to_owned()),
            ..artifact
        };
        assert_eq!(target_name(&artifact).unwrap(), "hermes");
    }
}
