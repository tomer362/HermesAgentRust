//! Release metadata, version identity and installer stamp helpers.
//!
//! Bounded port of upstream `hermes_cli/update_channel.py`, `hermes_cli/release_channels.py`,
//! `hermes_cli/version_info.py`, `scripts/write_install_stamp.py`,
//! `scripts/verify-bootstrap-version-stamp.py`, `scripts/releases/{semver,versioning,stamping}.py`.
//! All git-dependent helpers accept an injectable [`GitRunner`], and timestamps are explicit so
//! tests are deterministic. Pure tag/channel/versioning helpers are unit-tested seam APIs exposed
//! through `hermes release` and `hermes update --set-channel/--install-id`.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};

use hermes_config::document as doc;
use hermes_config::profile_config;

use crate::update_git::{COMMIT_BUILD_UPDATE_MESSAGE, GitRunner, github_repository_from_url};

pub const UPDATE_MECHANISMS: [&str; 5] = [
    "self",
    "app-installer",
    "electron-updater",
    "external",
    "microsoft-store",
];
pub const STAMP_SCHEMA_VERSION: u32 = 2;
pub const FALLBACK_COMMIT: &str = "0000000000000000000000000000000000000000";
pub const CHANNEL_MAIN: &str = "main";
pub const CHANNEL_STABLE: &str = "stable";
pub const CHANNEL_CANARY: &str = "canary";
pub const VERSIONING_SEED: &str = "0.21.5";
const RESERVED_CHANNEL_NAMES: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static regex")
}

fn stable_tag_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| regex(r"^v(?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$"))
}

fn canary_tag_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex(r"^canary\.(20\d{6}T\d{6}Z)-v((?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))$")
    })
}

fn commit_tag_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex(r"^commit\.(20\d{6}T\d{6}Z)-v((?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))$")
    })
}

fn legacy_canary_tag_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        regex(r"^v((?:0|[1-9]\d{0,2})\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*))\+canary\.(20\d{6}T\d{6}Z)$")
    })
}

fn canary_version_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| regex(r"^[0-9.]+[+]canary[.]20\d{6}T\d{6}Z$"))
}

fn sha40_re() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| regex(r"^[0-9a-f]{40}$"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TagKind {
    Stable,
    Canary,
    Commit,
}

/// `X.Y.Z` carried by a stable, canary or commit release tag, else `None`.
pub fn tag_core(tag: &str) -> Option<String> {
    let value = tag.trim();
    if stable_tag_re().is_match(value) {
        return Some(value[1..].to_owned());
    }
    if let Some(captures) = canary_tag_re()
        .captures(value)
        .or_else(|| commit_tag_re().captures(value))
    {
        return Some(captures[2].to_owned());
    }
    None
}

pub fn tag_kind(tag: &str) -> Option<TagKind> {
    let value = tag.trim();
    if stable_tag_re().is_match(value) {
        Some(TagKind::Stable)
    } else if canary_tag_re().is_match(value) {
        Some(TagKind::Canary)
    } else if commit_tag_re().is_match(value) {
        Some(TagKind::Commit)
    } else {
        None
    }
}

/// The version a release identity tag carries: `X.Y.Z`, `X.Y.Z+canary.<stamp>` or
/// `X.Y.Z+commit.<stamp>`.
pub fn release_version(tag: &str) -> Option<String> {
    let value = tag.trim();
    if stable_tag_re().is_match(value) {
        return Some(value[1..].to_owned());
    }
    if let Some(captures) = canary_tag_re().captures(value) {
        return Some(format!("{}+canary.{}", &captures[2], &captures[1]));
    }
    if let Some(captures) = commit_tag_re().captures(value) {
        return Some(format!("{}+commit.{}", &captures[2], &captures[1]));
    }
    None
}

/// Reads the retired `vX.Y.Z+canary.<stamp>` shape from already-published records.
pub fn published_release_version(tag: &str) -> Option<String> {
    if let Some(version) = release_version(tag) {
        return Some(version);
    }
    let value = tag.trim();
    legacy_canary_tag_re()
        .is_match(value)
        .then(|| value[1..].to_owned())
}

pub fn published_canary_timestamp(tag: &str) -> Option<String> {
    let value = tag.trim();
    if let Some(captures) = legacy_canary_tag_re().captures(value) {
        return Some(captures[2].to_owned());
    }
    canary_tag_re()
        .captures(value)
        .map(|captures| captures[1].to_owned())
}

pub fn is_canary_tag(tag: &str) -> bool {
    canary_tag_re().is_match(tag.trim())
}

pub fn canary_timestamp(tag: &str) -> Option<String> {
    canary_tag_re()
        .captures(tag.trim())
        .map(|captures| captures[1].to_owned())
}

pub fn is_commit_tag(tag: &str) -> bool {
    commit_tag_re().is_match(tag.trim())
}

pub fn commit_timestamp(tag: &str) -> Option<String> {
    commit_tag_re()
        .captures(tag.trim())
        .map(|captures| captures[1].to_owned())
}

pub fn stable_tag_for_version(version: &str) -> Option<String> {
    let tag = if version.starts_with('v') {
        version.to_owned()
    } else {
        format!("v{version}")
    };
    stable_tag_re().is_match(&tag).then_some(tag)
}

pub fn canary_tag_for_date(version: &str, date_utc: &str) -> Result<String> {
    let core = version.trim().trim_start_matches('v');
    if !stable_tag_re().is_match(&format!("v{core}")) {
        bail!("invalid stable version for canary: {version:?}");
    }
    if !regex(r"^20\d{6}T\d{6}Z$").is_match(date_utc) {
        bail!("invalid canary UTC timestamp: {date_utc:?}");
    }
    Ok(format!("canary.{date_utc}-v{core}"))
}

pub fn commit_tag_for_date(version: &str, date_utc: &str) -> Result<String> {
    let core = version.trim().trim_start_matches('v');
    if !stable_tag_re().is_match(&format!("v{core}")) {
        bail!("invalid version for a commit build: {version:?}");
    }
    if !regex(r"^20\d{6}T\d{6}Z$").is_match(date_utc) {
        bail!("invalid commit build UTC timestamp: {date_utc:?}");
    }
    Ok(format!("commit.{date_utc}-v{core}"))
}

// --- Version comparison and attempt refs ------------------------------------------------

pub fn is_stable_version(version: &str) -> bool {
    stable_tag_re().is_match(&format!("v{version}"))
}

pub fn is_canary_version(version: &str) -> bool {
    if !canary_version_re().is_match(version) {
        return false;
    }
    let core = version
        .split_once('+')
        .map(|(core, _)| core)
        .unwrap_or(version);
    stable_tag_re().is_match(&format!("v{core}"))
}

pub fn is_valid_version(version: &str) -> bool {
    is_stable_version(version) || is_canary_version(version)
}

pub fn compare_release_versions(left: &str, right: &str) -> Result<std::cmp::Ordering> {
    if !is_valid_version(left) || !is_valid_version(right) {
        bail!("invalid release version(s): {left:?}, {right:?}");
    }
    let core = |version: &str| -> Vec<u64> {
        version
            .split_once('+')
            .map(|(core, _)| core)
            .unwrap_or(version)
            .split('.')
            .filter_map(|part| part.parse::<u64>().ok())
            .collect()
    };
    Ok(core(left).cmp(&core(right)))
}

/// The version a final release tag names (`vX.Y.Z`), or `None` for claims/CalVer/non-tags.
pub fn version_from_tag(reference: &str) -> Option<String> {
    stable_tag_re()
        .is_match(reference)
        .then(|| reference[1..].to_owned())
}

pub fn parse_attempt_ref(reference: &str) -> Option<(String, u64)> {
    let captures = regex(r"^rc\.([1-9][0-9]*)-(v[^/]+)$").captures(reference)?;
    let version = version_from_tag(captures.get(2)?.as_str())?;
    let attempt = captures.get(1)?.as_str().parse::<u64>().ok()?;
    Some((version, attempt))
}

pub fn parse_marker_ref(reference: &str) -> Option<(String, u64)> {
    reference
        .strip_prefix("abandoned-")
        .and_then(parse_attempt_ref)
}

pub fn attempt_ref(version: &str, attempt: u64) -> Result<String> {
    let reference = format!("rc.{attempt}-v{version}");
    if parse_attempt_ref(&reference) != Some((version.to_owned(), attempt)) {
        bail!("invalid attempt ref: {version:?} attempt {attempt}");
    }
    Ok(reference)
}

pub fn marker_ref(version: &str, attempt: u64) -> Result<String> {
    Ok(format!("abandoned-{}", attempt_ref(version, attempt)?))
}

pub fn derive_next_version(published: Option<&str>, bump: &str) -> Result<String> {
    let base = published.unwrap_or(VERSIONING_SEED);
    if !is_stable_version(base) {
        bail!("invalid published version {base:?}");
    }
    let mut parts = base
        .split('.')
        .map(|part| part.parse::<u64>().context("parse version component"));
    let major = parts.next().transpose()?.unwrap_or(0);
    let minor = parts.next().transpose()?.unwrap_or(0);
    let patch = parts.next().transpose()?.unwrap_or(0);
    match bump {
        "major" => Ok(format!("{}.0.0", major + 1)),
        "minor" => Ok(format!("{major}.{}.0", minor + 1)),
        "patch" => Ok(format!("{major}.{minor}.{}", patch + 1)),
        other => bail!("unknown bump {other:?}"),
    }
}

pub fn next_attempt(version: &str, refs: &[String]) -> u64 {
    refs.iter()
        .filter_map(|reference| parse_attempt_ref(reference))
        .filter(|(found, _)| found == version)
        .map(|(_, attempt)| attempt)
        .max()
        .unwrap_or(0)
        + 1
}

pub fn outstanding_attempts<F>(refs: &[String], mut is_published: F) -> Vec<(String, u64, String)>
where
    F: FnMut(&str) -> bool,
{
    let cleared: std::collections::BTreeSet<(String, u64)> = refs
        .iter()
        .filter_map(|reference| parse_marker_ref(reference))
        .collect();
    let mut published: std::collections::BTreeMap<String, bool> = std::collections::BTreeMap::new();
    let mut outstanding = Vec::new();
    for reference in refs {
        let Some(parsed) = parse_attempt_ref(reference) else {
            continue;
        };
        if cleared.contains(&parsed) {
            continue;
        }
        let (version, attempt) = parsed;
        let published = *published
            .entry(version.clone())
            .or_insert_with(|| is_published(&version));
        if !published {
            outstanding.push((version, attempt, reference.clone()));
        }
    }
    outstanding
}

/// Decode an annotated release tag's JSON record, ignoring a trailing armored signature.
pub fn tag_record(raw: &str) -> Result<Value> {
    let record = raw.split("\n-----BEGIN ").next().unwrap_or(raw);
    serde_json::from_str(record).context("release tag record is not valid JSON")
}

// --- Channel protocol validation primitives --------------------------------------------

pub fn validate_channel_name(value: &str) -> Result<String> {
    if value.len() > 32
        || RESERVED_CHANNEL_NAMES.contains(&value)
        || !regex(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").is_match(value)
    {
        bail!("Invalid channel name");
    }
    Ok(value.to_owned())
}

pub fn validate_repository(value: &str) -> Result<String> {
    if !regex(r"^[A-Za-z0-9][A-Za-z0-9_-]*/[A-Za-z0-9][A-Za-z0-9_.-]*$").is_match(value) {
        bail!("Invalid repository");
    }
    Ok(value.to_owned())
}

pub fn require_sha256(value: &str) -> Result<String> {
    if !regex(r"^[a-f0-9]{64}$").is_match(value) {
        bail!("Invalid SHA256");
    }
    Ok(value.to_owned())
}

pub fn require_commit(value: &str) -> Result<String> {
    if !sha40_re().is_match(value) {
        bail!("Invalid commit");
    }
    Ok(value.to_owned())
}

pub fn build_prefix(build_id: &str) -> Result<String> {
    if !regex(r"^[a-f0-9]{32}$").is_match(build_id) {
        bail!("Invalid build ID");
    }
    Ok(format!("releases/channel-builds/{build_id}/"))
}

pub fn channel_key(name: &str) -> Result<String> {
    Ok(format!(
        "releases/channels/{}.json",
        validate_channel_name(name)?
    ))
}

pub fn artifact_key(value: &str) -> Result<String> {
    if !regex(r"^[A-Za-z0-9_./+-]+$").is_match(value) || !value.starts_with("releases/") {
        bail!("Invalid artifact key");
    }
    if !value
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
    {
        bail!("Invalid artifact key");
    }
    if value.split('/').any(|part| {
        let stem = part.split('.').next().unwrap_or(part).to_ascii_lowercase();
        RESERVED_CHANNEL_NAMES.contains(&stem.as_str()) || part.ends_with('.')
    }) {
        bail!("Invalid artifact key");
    }
    Ok(value.to_owned())
}

pub fn public_base(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        bail!("Invalid channel archive authority");
    };
    if rest.is_empty()
        || value.contains('%')
        || value.contains('\\')
        || value.contains(';')
        || value.chars().any(|ch| ch as u32 <= 32)
    {
        bail!("Invalid channel archive authority");
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || authority.contains('@') {
        bail!("Invalid channel archive authority");
    }
    let host = authority.split(':').next().unwrap_or(authority);
    if scheme != "https" && !(scheme == "http" && matches!(host, "127.0.0.1" | "localhost" | "::1"))
    {
        bail!("Invalid channel archive authority");
    }
    let path = format!("/{path}");
    if path.split('/').any(|part| part == "." || part == "..") {
        bail!("Invalid channel archive authority");
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

pub fn package_versions(sequence: u64) -> Result<(String, String)> {
    if sequence == 0 || sequence > (u32::MAX as u64) {
        bail!("Invalid sequence");
    }
    Ok((
        format!("0.0.{sequence}"),
        format!("0.{}.{}.0", sequence / 65536, sequence % 65536),
    ))
}

pub fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

// --- Install identity and channel records ------------------------------------------------

/// sha16 of the canonical install root path (`pm.environments.install_key`).
pub fn install_key(project_root: &Path) -> String {
    let canonical = fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .display()
        .to_string();
    crate::backup_archive::sha256_hex(canonical.as_bytes())[..16].to_owned()
}

pub fn read_stamp_value(root: &Path) -> Value {
    fs::read_to_string(root.join("install-stamp.json"))
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn package_channel(stamp: &Value) -> bool {
    let payload = stamp.get("payload").and_then(Value::as_str);
    let mechanism = stamp.get("updateMechanism").and_then(Value::as_str);
    matches!(payload, Some("bundled" | "light" | "runtime"))
        || matches!(
            mechanism,
            Some("electron-updater" | "app-installer" | "microsoft-store")
        )
}

fn git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot = root.join(".git");
    let mut gitdir = if dot.is_dir() {
        dot
    } else if dot.is_file() {
        let text = fs::read_to_string(&dot).ok()?;
        let target = text.trim().trim_start_matches("gitdir:").trim().to_owned();
        if target.is_empty() || !text.trim().starts_with("gitdir:") {
            return None;
        }
        let target = PathBuf::from(target);
        if target.is_absolute() {
            target
        } else {
            root.join(target)
        }
    } else {
        return None;
    };
    let common = gitdir.join("commondir");
    if let Ok(text) = fs::read_to_string(&common) {
        let target = PathBuf::from(text.trim());
        gitdir = if target.is_absolute() {
            target
        } else {
            gitdir.join(target)
        };
    }
    Some(gitdir)
}

/// True when `root` is a git checkout whose `remote.origin.url` names the official repository.
pub fn tracks_official_origin(root: &Path) -> bool {
    let Some(common) = git_common_dir(root) else {
        return false;
    };
    let Ok(text) = fs::read_to_string(common.join("config")) else {
        return false;
    };
    let mut in_origin = false;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_origin = line == "[remote \"origin\"]";
        } else if in_origin {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if key.trim() == "url"
                && github_repository_from_url(value.trim())
                    .is_some_and(|repo| repo.eq_ignore_ascii_case("nousresearch/hermes-agent"))
            {
                return true;
            }
        }
    }
    false
}

pub fn default_update_channel(root: &Path) -> Result<String> {
    let stamp = read_stamp_value(root);
    if !package_channel(&stamp) {
        return Ok(if tracks_official_origin(root) {
            CHANNEL_STABLE.to_owned()
        } else {
            CHANNEL_MAIN.to_owned()
        });
    }
    if stamp.get("source").and_then(Value::as_str) == Some("channel-build") {
        let channel = stamp
            .get("channelBuild")
            .and_then(|request| request.get("channel"))
            .and_then(Value::as_str)
            .context("Channel bundle has no baked subscription")?;
        return validate_channel_name(channel);
    }
    Ok(
        if is_canary_tag(stamp.get("tag").and_then(Value::as_str).unwrap_or("")) {
            CHANNEL_CANARY.to_owned()
        } else {
            CHANNEL_STABLE.to_owned()
        },
    )
}

pub fn channel_record_for(config: Option<&Value>, root: &Path) -> Option<Value> {
    let installs = config?.get("update")?.get("installs")?.as_object()?;
    installs.get(&install_key(root)).cloned()
}

pub fn resolve_update_channel(config: Option<&Value>, root: &Path) -> Result<String> {
    if package_channel(&read_stamp_value(root)) {
        return default_update_channel(root);
    }
    if let Some(channel) = channel_record_for(config, root)
        .and_then(|record| record.get("channel").cloned())
        .and_then(|value| value.as_str().map(str::to_owned))
    {
        return validate_channel_name(&channel);
    }
    default_update_channel(root)
}

/// Persist the channel record for `root` into config text, preserving comments and refusing
/// malformed `update`/`update.installs` shapes. Returns `(sha16, updated_config_text)`.
pub fn set_install_channel_config_text(
    config_text: &str,
    root: &Path,
    channel: &str,
) -> Result<(String, String)> {
    let root_for_stamp = root;
    if read_stamp_value(root_for_stamp)
        .get("source")
        .and_then(Value::as_str)
        == Some("commit-build")
    {
        bail!(COMMIT_BUILD_UPDATE_MESSAGE);
    }
    let channel = validate_channel_name(channel)?;
    let stamp = read_stamp_value(root_for_stamp);
    if package_channel(&stamp)
        || stamp.get("updateMechanism").and_then(Value::as_str) == Some("external")
    {
        let distribution = stamp
            .get("distribution")
            .and_then(Value::as_str)
            .unwrap_or("an external steward");
        bail!("channels don't apply here; updates are owned by {distribution}");
    }
    let existing = if config_text.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        doc::parse_document(config_text).context("config.yaml is not valid YAML")?
    };
    let Some(root_map) = existing.as_object() else {
        bail!("config.yaml is not a mapping");
    };
    if let Some(update) = root_map.get("update")
        && !update.is_object()
    {
        bail!("config key 'update' is not a mapping");
    }
    let existing_record = root_map
        .get("update")
        .and_then(|update| update.get("installs"));
    if let Some(installs) = existing_record
        && !installs.is_object()
    {
        bail!("config key 'update.installs' is not a mapping");
    }
    let sha16 = install_key(root_for_stamp);
    let mut record = existing_record
        .and_then(|installs| installs.get(&sha16))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    record.insert("path".to_owned(), Value::String(root.display().to_string()));
    record.insert("channel".to_owned(), Value::String(channel));
    let key = format!("update.installs.{sha16}");
    let updated = doc::set_text(config_text, &key, &Value::Object(record), false)
        .with_context(|| format!("write {key}"))?;
    Ok((sha16, updated))
}

/// Load, update and atomically persist this install's channel selection in `config_root/config.yaml`.
pub fn set_install_channel(
    config_root: &Path,
    install_root: &Path,
    channel: &str,
) -> Result<String> {
    fs::create_dir_all(config_root).with_context(|| format!("create {}", config_root.display()))?;
    let text = profile_config::read_config(config_root)?;
    let (sha16, updated) = set_install_channel_config_text(&text, install_root, channel)?;
    profile_config::write_config_text(config_root, &updated)?;
    Ok(sha16)
}

// --- Version identity -------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VersionInfo {
    pub base_version: String,
    pub derived_version: String,
    pub distance: Option<u64>,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub source: String,
    pub dirty: bool,
    pub commit_date: Option<i64>,
    pub distribution: Option<String>,
}

impl VersionInfo {
    pub fn display_version(&self) -> String {
        if self.base_version == "unknown" {
            return self.derived_version.clone();
        }
        derived_version(&self.base_version, self.distance, false, None)
    }

    pub fn code_identity(&self) -> Value {
        json!({
            "sha": self.commit,
            "short_sha": self.commit.as_deref().map(|sha| &sha[..sha.len().min(8)]),
            "version": self.base_version,
            "source": self.source,
            "commit_date": self.commit_date,
        })
    }
}

pub fn derived_version(
    base_version: &str,
    distance: Option<u64>,
    dirty: bool,
    short_commit: Option<&str>,
) -> String {
    if let Some(distance) = distance
        && distance > 0
    {
        let suffix = short_commit
            .filter(|sha| !sha.is_empty())
            .map(|sha| format!("{distance}.g{sha}"))
            .unwrap_or_else(|| distance.to_string());
        let dirty = if dirty && short_commit.is_some() {
            ".dirty"
        } else {
            ""
        };
        return format!("{base_version}+{suffix}{dirty}");
    }
    if dirty && distance.is_none() {
        return format!("{base_version}+?");
    }
    base_version.to_owned()
}

fn parse_nonnegative(value: Option<&str>) -> Option<u64> {
    value?.parse::<u64>().ok()
}

fn parse_stopped_git(git: &dyn GitRunner, cwd: &Path, values: &[&str]) -> Option<String> {
    crate::update_git::git_stdout(git, cwd, values)
}

/// Read provenance from `root/install-stamp.json`, mirroring upstream `_stamp_version_info`.
pub fn stamp_version_info(root: &Path) -> Result<Option<VersionInfo>> {
    let stamp_file = root.join("install-stamp.json");
    if !stamp_file.is_file() {
        return Ok(None);
    }
    let raw = match fs::read_to_string(&stamp_file) {
        Ok(raw) => raw,
        Err(_) => return Ok(None),
    };
    let data: Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(data) => data,
        Err(_) => return Ok(None),
    };
    let Some(object) = data.as_object() else {
        return Ok(None);
    };
    if !object.contains_key("commit") {
        return Ok(None);
    }
    let mechanism = object.get("updateMechanism").and_then(Value::as_str);
    if !mechanism.is_some_and(|value| UPDATE_MECHANISMS.contains(&value)) {
        bail!(
            "install-stamp.json at {} is missing a valid 'updateMechanism' (one of {})",
            stamp_file.display(),
            UPDATE_MECHANISMS.join(", ")
        );
    }
    if object.get("payload").and_then(Value::as_str) == Some("light") {
        bail!(
            "install-stamp.json at {} marks this artifact as 'light' (no agent runtime)",
            stamp_file.display()
        );
    }
    let commit = object
        .get("commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|commit| !commit.is_empty() && commit.chars().any(|ch| ch != '0'))
        .map(str::to_owned);
    let Some(commit) = commit else {
        return Ok(None);
    };
    let stamp_source = object.get("source").and_then(Value::as_str).unwrap_or("");
    let base_version = object
        .get("baseVersion")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let display_version = object
        .get("displayVersion")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| base_version.clone());
    let distance = match object.get("distance") {
        Some(Value::Number(number)) => number.as_u64(),
        Some(Value::String(text)) => parse_nonnegative(Some(text)),
        _ => None,
    };
    let source = match stamp_source {
        "commit-build" | "ci" | "docker" | "fallback" | "git" | "local" | "nix" => stamp_source,
        _ => "build",
    }
    .to_owned();
    let distribution = object
        .get("distribution")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "docker" | "nix" | "desktop-app" | "apt-termux"))
        .map(str::to_owned);
    let commit_date = object.get("commitDate").and_then(Value::as_i64);
    Ok(Some(VersionInfo {
        base_version,
        derived_version: display_version,
        distance,
        commit: Some(commit),
        branch: object
            .get("branch")
            .and_then(Value::as_str)
            .filter(|branch| !branch.is_empty())
            .map(str::to_owned),
        source,
        dirty: object
            .get("dirty")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        commit_date,
        distribution,
    }))
}

fn calver_release_version(git: &dyn GitRunner, repo: &Path) -> Option<(String, u64)> {
    let described = parse_stopped_git(
        git,
        repo,
        &[
            "describe",
            "--tags",
            "--long",
            "--match",
            "v2[0-9][0-9][0-9].*",
            "HEAD",
        ],
    )?;
    let mut parts = described.rsplitn(3, '-');
    let _hash = parts.next()?;
    let count = parts.next()?;
    let tag = parts.next()?;
    let distance = count.parse::<u64>().ok()?;
    let pyproject = parse_stopped_git(git, repo, &["show", &format!("{tag}:pyproject.toml")])?;
    let version = pyproject
        .lines()
        .find_map(|line| line.trim().strip_prefix("version"))
        .and_then(|rest| rest.trim_start().strip_prefix('='))
        .map(|rest| rest.trim().trim_matches('"').to_owned())?;
    if !stable_tag_re().is_match(&format!("v{version}")) {
        return None;
    }
    Some((version, distance))
}

fn parse_stable_core(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Git provenance for a source checkout (`hermes_cli/version_info.py::_git_version_info`).
pub fn git_version_info(git: &dyn GitRunner, repo: &Path, include_untracked: bool) -> VersionInfo {
    let commit = parse_stopped_git(git, repo, &["rev-parse", "HEAD"]);
    let branch = parse_stopped_git(git, repo, &["branch", "--show-current"]);
    let commit_date = parse_stopped_git(git, repo, &["log", "-1", "--format=%ct", "HEAD"])
        .and_then(|raw| raw.parse::<i64>().ok());
    let mut status_args = vec!["--no-optional-locks", "status", "--porcelain"];
    if !include_untracked {
        status_args.push("-uno");
    }
    let dirty = git
        .run(
            repo,
            &status_args
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>(),
        )
        .map(|output| output.success && !output.stdout.trim().is_empty())
        .unwrap_or(false);
    let tags = parse_stopped_git(git, repo, &["tag", "--merged", "HEAD", "--list", "v[0-9]*"])
        .unwrap_or_default();
    let mut releases: Vec<String> = tags
        .lines()
        .map(str::trim)
        .filter(|tag| stable_tag_re().is_match(tag))
        .map(|tag| tag[1..].to_owned())
        .collect();
    releases.sort_by_key(|version| parse_stable_core(version).unwrap_or((0, 0, 0)));
    let (base_version, distance): (String, Option<u64>) = if let Some(latest) = releases.last() {
        let distance = parse_stopped_git(
            git,
            repo,
            &["rev-list", "--count", &format!("v{latest}..HEAD")],
        )
        .and_then(|value| parse_nonnegative(Some(&value)));
        (latest.clone(), distance)
    } else if let Some((version, distance)) = calver_release_version(git, repo) {
        (version, Some(distance))
    } else {
        ("unknown".to_owned(), None)
    };
    let short_commit = parse_stopped_git(git, repo, &["rev-parse", "--short=7", "HEAD"]);
    let derived = if base_version == "unknown"
        && let Some(short) = short_commit.as_deref()
    {
        format!("git.{short}{}", if dirty { ".dirty" } else { "" })
    } else {
        derived_version(&base_version, distance, dirty, short_commit.as_deref())
    };
    VersionInfo {
        base_version,
        derived_version: derived,
        distance,
        commit,
        branch,
        source: "git".to_owned(),
        dirty,
        commit_date,
        distribution: None,
    }
}

/// Resolve version identity from install stamp first, live git second, unknown third.
pub fn resolve_version_info(
    git: &dyn GitRunner,
    root: &Path,
    include_untracked: bool,
) -> VersionInfo {
    if let Ok(Some(info)) = stamp_version_info(root) {
        return info;
    }
    if root.join(".git").exists() {
        return git_version_info(git, root, include_untracked);
    }
    VersionInfo {
        base_version: "unknown".to_owned(),
        derived_version: "unknown".to_owned(),
        distance: None,
        commit: None,
        branch: None,
        source: "unknown".to_owned(),
        dirty: false,
        commit_date: None,
        distribution: None,
    }
}

// --- Install stamps ---------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct InstallStampInput {
    pub update_mechanism: String,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    pub base_version: Option<String>,
    pub display_version: Option<String>,
    pub distance: Option<u64>,
    pub commit_date: Option<i64>,
    pub source: Option<String>,
    pub distribution: Option<String>,
    pub runtime_dir: Option<String>,
    /// `bootstrap` (default), `bundled`, `light`, `store` or `runtime`.
    pub payload_variant: Option<String>,
    pub payload_tag: Option<String>,
    pub commit_build: Option<String>,
    pub channel_request: Option<Value>,
    /// ISO-8601 UTC timestamp supplied by the caller (CLI uses `Utc::now()`).
    pub built_at: String,
    /// `GITHUB_SHA` / branch ref values resolved by the caller for testable CI parity.
    pub ci_commit: Option<String>,
    pub ci_branch: Option<String>,
}

pub fn build_install_stamp(
    git: &dyn GitRunner,
    repo: &Path,
    input: &InstallStampInput,
) -> Result<Value> {
    if !UPDATE_MECHANISMS.contains(&input.update_mechanism.as_str()) {
        bail!(
            "invalid --update-mechanism {:?} (expected one of {})",
            input.update_mechanism,
            UPDATE_MECHANISMS.join(", ")
        );
    }
    let mut update_mechanism = input.update_mechanism.clone();
    let commit_admitted = input.commit.is_some();
    let mut commit = input.commit.clone().map(|value| value.trim().to_owned());
    let mut source = input.source.clone().unwrap_or_else(|| "local".to_owned());
    let mut base_version = input.base_version.clone();
    let mut dirty = input.dirty;
    let mut distance = input.distance;
    let mut commit_date = input.commit_date;
    let mut channel_request = input.channel_request.clone();
    let commit_build = input
        .commit_build
        .clone()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let payload_tag = input
        .payload_tag
        .clone()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());

    if let Some(request) = &channel_request {
        if commit_build.is_some() || payload_tag.is_some() {
            bail!("channel request conflicts with commit-build or tag identity");
        }
        let variant = input.payload_variant.as_deref().unwrap_or("");
        if variant != "bundled"
            || !matches!(
                update_mechanism.as_str(),
                "electron-updater" | "app-installer"
            )
        {
            bail!("channel builds require a bundled native update owner");
        }
        let request_commit = request
            .get("commit")
            .and_then(Value::as_str)
            .context("channel request is missing commit")?
            .to_owned();
        let head = parse_stopped_git(git, repo, &["rev-parse", "HEAD"]);
        if head.as_deref() != Some(request_commit.as_str())
            || commit
                .as_deref()
                .is_some_and(|value| value != request_commit)
        {
            bail!("channel build identity does not match checkout HEAD");
        }
        let request_version = request
            .get("sourceVersion")
            .and_then(Value::as_str)
            .context("channel request is missing sourceVersion")?
            .to_owned();
        commit = Some(request_commit.clone());
        source = "channel-build".to_owned();
        base_version = Some(request_version);
        dirty = Some(false);
        distance = Some(0);
        commit_date = parse_stopped_git(git, repo, &["log", "-1", "--format=%ct", "HEAD"])
            .and_then(|value| value.parse::<i64>().ok());
    }

    if let Some(build_commit) = &commit_build {
        if !sha40_re().is_match(build_commit) {
            bail!("commit build identity must be a 40-character lowercase hex sha");
        }
        let tag_is_commit = payload_tag.as_deref().is_some_and(is_commit_tag);
        if payload_tag.is_some() && !tag_is_commit {
            bail!("Commit builds cannot also select a release tag");
        }
        if build_commit != commit.as_deref().unwrap_or(build_commit) {
            bail!("Commit build identity does not match the checkout HEAD");
        }
        let head = parse_stopped_git(git, repo, &["rev-parse", "HEAD"]);
        if head.as_deref() != Some(build_commit.as_str()) {
            bail!("Commit build identity does not match the checkout HEAD");
        }
        commit = Some(build_commit.clone());
        source = "commit-build".to_owned();
        update_mechanism = "external".to_owned();
    } else if payload_tag.as_deref().is_some_and(is_commit_tag) {
        bail!("A commit build tag requires HERMES_BUILD_COMMIT (the commit identity)");
    }

    if commit.is_none()
        && let Some(ci_commit) = input.ci_commit.as_deref().filter(|value| !value.is_empty())
    {
        commit = Some(ci_commit.to_owned());
        source = "ci".to_owned();
    }
    if commit.is_none() {
        commit = parse_stopped_git(git, repo, &["rev-parse", "HEAD"]);
        if commit.is_some() {
            source = "local".to_owned();
        }
    }
    let commit = match commit {
        Some(commit) => commit,
        None => {
            source = "fallback".to_owned();
            FALLBACK_COMMIT.to_owned()
        }
    };

    let branch = if commit_build.is_some() || channel_request.is_some() {
        None
    } else if let Some(branch) = input.branch.clone() {
        Some(branch).filter(|value| !value.trim().is_empty())
    } else if let Some(branch) = input
        .ci_branch
        .clone()
        .filter(|value| !value.trim().is_empty())
    {
        Some(branch)
    } else {
        parse_stopped_git(git, repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .filter(|branch| branch != "HEAD")
    };

    let dirty = match dirty {
        Some(dirty) => dirty,
        None => parse_stopped_git(git, repo, &["status", "--porcelain", "-uno"])
            .is_some_and(|text| !text.is_empty()),
    };

    if base_version.is_none() && !commit_admitted {
        bail!(
            "install stamps require an explicit base version or commit; leave local development trees unstamped so runtime identity can come from Git"
        );
    }
    let mut display_version = input.display_version.clone();
    if base_version.is_none() && display_version.is_none() {
        display_version = Some(format!(
            "git.{}{}",
            &commit[..commit.len().min(7)],
            if dirty { ".dirty" } else { "" }
        ));
    }
    if commit_date.is_none() {
        commit_date = parse_stopped_git(git, repo, &["log", "-1", "--format=%ct", "HEAD"])
            .and_then(|value| value.parse::<i64>().ok());
    }
    if display_version.is_none() {
        let base = base_version.clone().unwrap_or_else(|| "unknown".to_owned());
        display_version = Some(if distance.is_some_and(|distance| distance > 0) {
            format!("{base}+{}", distance.unwrap_or(0))
        } else if dirty && distance.is_none() {
            format!("{base}+?")
        } else {
            base
        });
    }

    let variant = input.payload_variant.as_deref().unwrap_or("").trim();
    if !matches!(
        variant,
        "" | "bootstrap" | "bundled" | "light" | "store" | "runtime"
    ) {
        bail!(
            "unknown payload variant {variant:?} (expected unset, 'bootstrap', 'bundled', 'light', 'store', or 'runtime')"
        );
    }
    let payload = match variant {
        "store" => "bundled",
        "" => "bootstrap",
        other => other,
    };
    if payload != "bootstrap"
        && commit_build.is_none()
        && channel_request.is_none()
        && !payload_tag
            .as_deref()
            .is_some_and(|tag| stable_tag_re().is_match(tag) || is_canary_tag(tag))
    {
        bail!(
            "payload {payload:?} requires HERMES_PAYLOAD_TAG=vX.Y.Z or canary.YYYYMMDDTHHMMSSZ-vX.Y.Z (got {:?})",
            payload_tag
        );
    }

    let mut stamp = Map::new();
    stamp.insert("schemaVersion".to_owned(), json!(STAMP_SCHEMA_VERSION));
    stamp.insert("commit".to_owned(), json!(commit));
    stamp.insert("commitDate".to_owned(), json!(commit_date));
    stamp.insert("branch".to_owned(), json!(branch));
    stamp.insert("builtAt".to_owned(), json!(input.built_at));
    stamp.insert("dirty".to_owned(), json!(dirty));
    stamp.insert("source".to_owned(), json!(source));
    stamp.insert("distribution".to_owned(), json!(input.distribution));
    stamp.insert("updateMechanism".to_owned(), json!(update_mechanism));
    stamp.insert("baseVersion".to_owned(), json!(base_version));
    stamp.insert("displayVersion".to_owned(), json!(display_version));
    stamp.insert("distance".to_owned(), json!(distance));
    stamp.insert("payload".to_owned(), json!(payload));
    stamp.insert(
        "tag".to_owned(),
        json!(if payload != "bootstrap" {
            payload_tag
        } else {
            None
        }),
    );
    if let Some(request) = channel_request.take() {
        let channel = request.get("channel").and_then(Value::as_str).unwrap_or("");
        let sequence = request.get("sequence").and_then(Value::as_u64).unwrap_or(0);
        let version = request
            .get("sourceVersion")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        stamp.insert(
            "displayVersion".to_owned(),
            json!(format!(
                "{version} ({channel} #{sequence}, {})",
                &commit[..commit.len().min(7)]
            )),
        );
        stamp.insert("channelBuild".to_owned(), request);
    }
    if let Some(runtime_dir) = input
        .runtime_dir
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        stamp.insert("runtimeDir".to_owned(), json!(runtime_dir));
    }
    Ok(Value::Object(stamp))
}

pub fn write_install_stamp(
    git: &dyn GitRunner,
    repo: &Path,
    output: &Path,
    input: &InstallStampInput,
) -> Result<Value> {
    let stamp = build_install_stamp(git, repo, input)?;
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(&stamp)?;
    text.push('\n');
    fs::write(output, text).with_context(|| format!("write {}", output.display()))?;
    Ok(stamp)
}

// --- Bootstrap version stamp verification ----------------------------------------------

/// Verify `.hermes-bootstrap-complete` against the installed checkout (`scripts/verify-bootstrap-version-stamp.py`).
pub fn verify_bootstrap_stamp(
    git: &dyn GitRunner,
    stamp_path: &Path,
    repo: &Path,
    expect_commit: Option<&str>,
    expect_branch: Option<&str>,
    source_stamp: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    let text = match fs::read_to_string(stamp_path) {
        Ok(text) => text,
        Err(error) => {
            errors.push(format!(
                "cannot read stamp {}: {error}",
                stamp_path.display()
            ));
            return errors;
        }
    };
    let raw = match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(value) => value,
        Err(error) => {
            errors.push(format!("stamp is not valid JSON: {error}"));
            return errors;
        }
    };
    let Some(stamp) = raw.as_object() else {
        errors.push(format!(
            "stamp top level is {}, expected object",
            match raw {
                Value::Array(_) => "list",
                Value::String(_) => "str",
                Value::Null => "NoneType",
                _ => "value",
            }
        ));
        return errors;
    };
    if stamp.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
        errors.push(format!(
            "schemaVersion {}, expected 1",
            stamp.get("schemaVersion").cloned().unwrap_or(Value::Null)
        ));
    }
    let commit = match stamp.get("pinnedCommit").and_then(Value::as_str) {
        Some(commit) if sha40_re().is_match(commit) => Some(commit.to_owned()),
        other => {
            errors.push(format!(
                "pinnedCommit {other:?} is not a full 40-char lowercase hex sha"
            ));
            None
        }
    };
    let branch = match stamp.get("pinnedBranch").and_then(Value::as_str) {
        Some(branch) if !branch.is_empty() => Some(branch.to_owned()),
        other => {
            errors.push(format!("pinnedBranch {other:?} is empty"));
            None
        }
    };
    match stamp.get("completedAt").and_then(Value::as_str) {
        None => errors.push(format!(
            "completedAt {:?} is missing",
            stamp.get("completedAt").cloned().unwrap_or(Value::Null)
        )),
        Some(completed) => match DateTime::parse_from_rfc3339(completed) {
            Ok(parsed) if parsed.offset().local_minus_utc() == 0 => {}
            Ok(_) => errors.push(format!("completedAt {completed:?} is not UTC")),
            Err(_) => errors.push(format!(
                "completedAt {completed:?} does not parse as ISO-8601"
            )),
        },
    }
    let head = parse_stopped_git(git, repo, &["rev-parse", "HEAD"]);
    if let Some(commit) = &commit {
        match &head {
            None => errors.push(format!(
                "could not read HEAD of {} to compare with pinnedCommit",
                repo.display()
            )),
            Some(actual) if actual != commit => errors.push(format!(
                "pinnedCommit {} != installed HEAD {}",
                &commit[..commit.len().min(12)],
                &actual[..actual.len().min(12)]
            )),
            _ => {}
        }
        if let Some(expected) = expect_commit
            && commit != expected
        {
            errors.push(format!(
                "pinnedCommit {} != expected {}",
                &commit[..commit.len().min(12)],
                &expected[..expected.len().min(12)]
            ));
        }
    }
    if let Some(branch) = &branch {
        let actual = parse_stopped_git(git, repo, &["rev-parse", "--abbrev-ref", "HEAD"]);
        if let Some(expected) = expect_branch {
            if branch != expected {
                errors.push(format!("pinnedBranch {branch:?} != expected {expected:?}"));
            }
        } else if let Some(actual) = actual
            && actual != "HEAD"
            && &actual != branch
        {
            errors.push(format!(
                "pinnedBranch {branch:?} != checked-out branch {actual:?}"
            ));
        }
    }
    if source_stamp {
        let (present, canonical_commit) = match fs::read_to_string(repo.join("install-stamp.json"))
        {
            Ok(text) => match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
                Ok(Value::Object(map)) => (
                    true,
                    map.get("commit")
                        .and_then(Value::as_str)
                        .filter(|commit| !commit.is_empty())
                        .map(str::to_owned),
                ),
                _ => (false, None),
            },
            Err(_) => (false, None),
        };
        if !present {
            errors.push(format!(
                "no {}/install-stamp.json — the install carries no source identity stamp",
                repo.display()
            ));
        } else if let Some(canonical_commit) = canonical_commit {
            if let Some(head) = &head
                && &canonical_commit != head
            {
                errors.push(format!(
                    "canonical stamp commit {} != installed HEAD {}",
                    &canonical_commit[..canonical_commit.len().min(12)],
                    &head[..head.len().min(12)]
                ));
            }
        } else {
            errors.push(format!(
                "{}/install-stamp.json names no commit",
                repo.display()
            ));
        }
    }
    errors
}

// --- External builder version stamping -------------------------------------------------

fn rewrite_preserving_newline(
    path: &Path,
    pattern: &str,
    replacement: &str,
    count: usize,
) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let has_bom = raw.starts_with(&[0xEF, 0xBB, 0xBF]);
    let body = if has_bom { &raw[3..] } else { &raw[..] };
    let text = String::from_utf8(body.to_vec())
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    let crlf = text.contains("\r\n");
    let normalized = text.replace("\r\n", "\n");
    let updated = regex(pattern)
        .replacen(&normalized, count, replacement)
        .into_owned();
    let mut bytes = Vec::new();
    if has_bom {
        bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    }
    let output = if crlf {
        updated.replace('\n', "\r\n")
    } else {
        updated
    };
    bytes.extend_from_slice(output.as_bytes());
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(true)
}

/// Rewrite external builder version inputs under `tree` (`scripts/releases/stamping.py`).
pub fn stamp_external_builders(tree: &Path, version: &str) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    let nix_package = tree.join("nix").join("hermes-agent.nix");
    if rewrite_preserving_newline(
        &nix_package,
        r#"(?m)^  version \? "[^"]+","#,
        &format!("  version ? \"{version}\","),
        1,
    )? {
        written.push(nix_package);
    }
    let installer = tree
        .join("apps")
        .join("bootstrap-installer")
        .join("src-tauri");
    let tauri = installer.join("tauri.conf.json");
    if rewrite_preserving_newline(
        &tauri,
        r#"("version"\s*:\s*)"[^"]+""#,
        &format!("$1\"{version}\""),
        0,
    )? {
        written.push(tauri);
    }
    let cargo = installer.join("Cargo.toml");
    if rewrite_preserving_newline(
        &cargo,
        r#"(?m)^version\s*=\s*"[^"]+""#,
        &format!("version = \"{version}\""),
        1,
    )? {
        written.push(cargo);
    }
    if installer.is_dir() {
        validate_bootstrap_version(&installer, version)?;
    }
    Ok(written)
}

pub fn validate_bootstrap_version(installer: &Path, version: &str) -> Result<()> {
    let tauri_text = fs::read_to_string(installer.join("tauri.conf.json"))
        .context("read bootstrap installer tauri.conf.json")?;
    let tauri: Value = serde_json::from_str(tauri_text.trim_start_matches('\u{feff}'))
        .context("parse bootstrap installer tauri.conf.json")?;
    let tauri_version = tauri.get("version").and_then(Value::as_str);
    let cargo_text = fs::read_to_string(installer.join("Cargo.toml"))
        .context("read bootstrap installer Cargo.toml")?;
    let cargo_version = cargo_text.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("version")?.trim_start();
        let rest = rest.strip_prefix('=')?.trim();
        rest.strip_prefix('"')?.strip_suffix('"')
    });
    let mut mismatches = Vec::new();
    if tauri_version != Some(version) {
        mismatches.push(format!("Tauri config: {tauri_version:?}"));
    }
    if cargo_version != Some(version) {
        mismatches.push(format!("Cargo package: {cargo_version:?}"));
    }
    if !mismatches.is_empty() {
        bail!(
            "Bootstrap installer version differs from {version}: {}",
            mismatches.join(", ")
        );
    }
    Ok(())
}

/// CLI-facing options for `hermes release stamp` (collects process env CI vars into the input).
#[derive(Clone, Debug, Default)]
pub struct StampCliOptions {
    pub update_mechanism: String,
    pub commit: Option<String>,
    pub branch: Option<String>,
    pub dirty: Option<bool>,
    pub base_version: Option<String>,
    pub display_version: Option<String>,
    pub distance: Option<u64>,
    pub commit_date: Option<i64>,
    pub source: Option<String>,
    pub distribution: Option<String>,
    pub runtime_dir: Option<String>,
    pub payload_variant: Option<String>,
    pub payload_tag: Option<String>,
    pub built_at: Option<String>,
}

pub fn cli_stamp_input(options: StampCliOptions) -> InstallStampInput {
    InstallStampInput {
        update_mechanism: options.update_mechanism,
        commit: options.commit,
        branch: options.branch,
        dirty: options.dirty,
        base_version: options.base_version,
        display_version: options.display_version,
        distance: options.distance,
        commit_date: options.commit_date,
        source: options.source,
        distribution: options.distribution,
        runtime_dir: options.runtime_dir,
        payload_variant: options.payload_variant,
        payload_tag: options
            .payload_tag
            .or_else(|| std::env::var("HERMES_PAYLOAD_TAG").ok()),
        commit_build: std::env::var("HERMES_BUILD_COMMIT")
            .ok()
            .filter(|value| !value.is_empty()),
        channel_request: None,
        built_at: options.built_at.unwrap_or_else(|| Utc::now().to_rfc3339()),
        ci_commit: std::env::var("GITHUB_SHA")
            .ok()
            .filter(|value| !value.is_empty()),
        ci_branch: std::env::var("GITHUB_REF_NAME")
            .ok()
            .or_else(|| std::env::var("GITHUB_HEAD_REF").ok())
            .filter(|value| !value.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_git::{GitOutput, GitRunner};
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeGit {
        calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
        responses: Mutex<Vec<(Vec<String>, GitOutput)>>,
    }

    impl FakeGit {
        fn respond(&self, args: &[&str], stdout: &str) {
            self.responses.lock().unwrap().push((
                args.iter().map(|value| (*value).to_owned()).collect(),
                GitOutput {
                    code: Some(0),
                    success: true,
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                },
            ));
        }
    }

    impl GitRunner for FakeGit {
        fn run(&self, cwd: &Path, args: &[String]) -> std::result::Result<GitOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((cwd.to_path_buf(), args.to_vec()));
            let responses = self.responses.lock().unwrap();
            if let Some((_, output)) = responses.iter().find(|(expected, _)| expected == args) {
                return Ok(output.clone());
            }
            Ok(GitOutput {
                code: Some(1),
                success: false,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn tag_grammar_and_versions_match_upstream_shapes() {
        assert_eq!(tag_kind("v0.19.0"), Some(TagKind::Stable));
        assert_eq!(release_version("v0.19.0").as_deref(), Some("0.19.0"));
        assert!(is_canary_tag("canary.20260101T120000Z-v0.19.0"));
        assert_eq!(
            release_version("canary.20260101T120000Z-v0.19.0").as_deref(),
            Some("0.19.0+canary.20260101T120000Z")
        );
        assert_eq!(
            canary_timestamp("canary.20260101T120000Z-v0.19.0").as_deref(),
            Some("20260101T120000Z")
        );
        assert_eq!(
            published_release_version("v0.19.0+canary.20260101T120000Z").as_deref(),
            Some("0.19.0+canary.20260101T120000Z")
        );
        assert_eq!(
            published_canary_timestamp("v0.19.0+canary.20260101T120000Z").as_deref(),
            Some("20260101T120000Z")
        );
        assert!(is_commit_tag("commit.20260101T120000Z-v0.19.0"));
        assert_eq!(tag_kind("v2026.7.20"), None);
        assert_eq!(
            tag_core("canary.20260101T120000Z-v0.19.0").as_deref(),
            Some("0.19.0")
        );
        assert_eq!(
            canary_tag_for_date("v0.19.0", "20260101T120000Z").unwrap(),
            "canary.20260101T120000Z-v0.19.0"
        );
        assert!(canary_tag_for_date("v2026.7.20", "20260101T120000Z").is_err());
        assert_eq!(
            commit_tag_for_date("0.19.0", "20260101T120000Z").unwrap(),
            "commit.20260101T120000Z-v0.19.0"
        );
    }

    #[test]
    fn version_compare_and_attempt_refs() {
        assert!(is_stable_version("0.19.0"));
        assert!(is_canary_version("0.19.0+canary.20260101T120000Z"));
        assert!(!is_valid_version("2026.7.20"));
        assert_eq!(
            compare_release_versions("0.19.0+canary.20260101T120000Z", "0.19.0").unwrap(),
            std::cmp::Ordering::Equal
        );
        assert_eq!(
            compare_release_versions("0.20.0", "0.19.9").unwrap(),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            derive_next_version(Some("0.21.5"), "patch").unwrap(),
            "0.21.6"
        );
        assert_eq!(derive_next_version(None, "minor").unwrap(), "0.22.0");
        assert_eq!(
            derive_next_version(Some("0.21.5"), "major").unwrap(),
            "1.0.0"
        );
        assert!(derive_next_version(Some("0.21.5"), "huge").is_err());
        assert_eq!(version_from_tag("v0.21.5").as_deref(), Some("0.21.5"));
        assert_eq!(version_from_tag("v2026.9.24"), None);
        assert_eq!(attempt_ref("0.21.5", 2).unwrap(), "rc.2-v0.21.5");
        assert_eq!(marker_ref("0.21.5", 2).unwrap(), "abandoned-rc.2-v0.21.5");
        assert_eq!(
            parse_attempt_ref("rc.2-v0.21.5"),
            Some(("0.21.5".to_owned(), 2))
        );
        assert_eq!(
            parse_marker_ref("abandoned-rc.2-v0.21.5"),
            Some(("0.21.5".to_owned(), 2))
        );
        assert_eq!(
            next_attempt(
                "0.21.5",
                &[
                    "rc.1-v0.21.5".to_owned(),
                    "rc.3-v0.21.5".to_owned(),
                    "rc.9-v0.22.0".to_owned()
                ]
            ),
            4
        );
        let outstanding = outstanding_attempts(
            &[
                "rc.1-v0.21.5".to_owned(),
                "abandoned-rc.2-v0.21.5".to_owned(),
                "rc.2-v0.21.5".to_owned(),
                "v0.22.0".to_owned(),
            ],
            |version| version == "0.22.0",
        );
        assert_eq!(
            outstanding,
            vec![("0.21.5".to_owned(), 1, "rc.1-v0.21.5".to_owned())]
        );
        assert_eq!(
            tag_record("{\"a\":1}\n-----BEGIN PGP SIGNATURE-----\nabc").unwrap(),
            json!({"a": 1})
        );
    }

    #[test]
    fn channel_protocol_validation() {
        assert_eq!(validate_channel_name("canary").unwrap(), "canary");
        assert!(validate_channel_name("Bad Name").is_err());
        assert!(validate_channel_name("con").is_err());
        assert!(validate_channel_name(&"a".repeat(33)).is_err());
        assert!(validate_repository("NousResearch/hermes-agent").is_ok());
        assert!(require_sha256(&"a".repeat(64)).is_ok());
        assert!(require_commit(&"a".repeat(40)).is_ok());
        assert_eq!(
            build_prefix(&"a".repeat(32)).unwrap(),
            format!("releases/channel-builds/{}/", "a".repeat(32))
        );
        assert_eq!(
            channel_key("canary").unwrap(),
            "releases/channels/canary.json"
        );
        assert_eq!(
            artifact_key("releases/tag/x/file.zip").unwrap(),
            "releases/tag/x/file.zip"
        );
        assert!(artifact_key("releases/../evil").is_err());
        assert!(artifact_key("other/x").is_err());
        assert!(public_base("https://example.com/assets/").is_ok());
        assert!(public_base("http://example.com").is_err());
        assert!(public_base("http://127.0.0.1:8080").is_ok());
        assert_eq!(
            package_versions(1).unwrap(),
            ("0.0.1".to_owned(), "0.0.1.0".to_owned())
        );
        assert_eq!(
            package_versions(65537).unwrap(),
            ("0.0.65537".to_owned(), "0.1.1.0".to_owned())
        );
        assert!(package_versions(0).is_err());
        let bytes = canonical_json(&json!({"b": 1, "a": 2})).unwrap();
        assert_eq!(bytes, b"{\"a\":2,\"b\":1}\n");
    }

    #[test]
    fn install_identity_channel_record_and_config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("install");
        fs::create_dir_all(&root).unwrap();
        let key = install_key(&root);
        assert_eq!(key.len(), 16);
        assert_eq!(
            default_update_channel(&root).unwrap(),
            CHANNEL_MAIN,
            "a non-git local tree does not track the official origin"
        );
        let git_dir = root.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(
            git_dir.join("config"),
            "[remote \"origin\"]\n\turl = https://github.com/NousResearch/hermes-agent.git\n",
        )
        .unwrap();
        assert!(tracks_official_origin(&root));
        assert_eq!(default_update_channel(&root).unwrap(), CHANNEL_STABLE);

        let before = "# keep\nmodel:\n  default: test\n";
        // The channel record keys the install path, not the config home.
        let (sha16, updated) = set_install_channel_config_text(before, &root, "canary").unwrap();
        assert_eq!(sha16, key);
        let parsed = doc::parse_document(&updated).unwrap();
        assert_eq!(
            parsed["update"]["installs"][&key]["channel"],
            json!("canary")
        );
        assert_eq!(parsed["model"]["default"], json!("test"));
        assert_eq!(
            resolve_update_channel(Some(&parsed), &root).unwrap(),
            "canary"
        );
        assert!(updated.starts_with("# keep\n"));

        let malformed = "update: not-a-map\n";
        let error = set_install_channel_config_text(malformed, &root, "stable").unwrap_err();
        assert!(
            error.to_string().contains("'update' is not a mapping"),
            "{error:#}"
        );

        // Sealed/package installs refuse channel changes and resolve from the stamp.
        let sealed = dir.path().join("sealed");
        fs::create_dir_all(&sealed).unwrap();
        fs::write(
            sealed.join("install-stamp.json"),
            r#"{"updateMechanism":"external","distribution":"nix"}"#,
        )
        .unwrap();
        let error = set_install_channel_config_text("", &sealed, "stable").unwrap_err();
        assert!(error.to_string().contains("nix"), "{error}");
        let bundle = dir.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(
            bundle.join("install-stamp.json"),
            r#"{"updateMechanism":"electron-updater","payload":"bundled","tag":"canary.20260101T120000Z-v0.19.0"}"#,
        )
        .unwrap();
        assert_eq!(default_update_channel(&bundle).unwrap(), CHANNEL_CANARY);
    }

    #[test]
    fn version_info_from_stamp_git_and_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("install-stamp.json"),
            json!({
                "schemaVersion": 2,
                "commit": "abcdef1234567890abcdef1234567890abcdef12",
                "commitDate": 1700000000,
                "branch": "main",
                "source": "ci",
                "updateMechanism": "external",
                "baseVersion": "0.19.0",
                "displayVersion": "0.19.0+3.gabcdef1",
                "distance": 3,
                "distribution": "docker",
                "dirty": false
            })
            .to_string(),
        )
        .unwrap();
        let info = stamp_version_info(root).unwrap().unwrap();
        assert_eq!(info.base_version, "0.19.0");
        assert_eq!(info.display_version(), "0.19.0+3");
        assert_eq!(info.code_identity()["short_sha"], json!("abcdef12"));
        let git = FakeGit::default();
        assert_eq!(resolve_version_info(&git, root, false), info);

        fs::write(
            root.join("install-stamp.json"),
            r#"{"commit":"abcdef1234567890abcdef1234567890abcdef12","updateMechanism":"bogus"}"#,
        )
        .unwrap();
        assert!(stamp_version_info(root).is_err());
        // Resolver degrades a malformed stamp to git/unknown rather than crashing.
        assert_eq!(resolve_version_info(&git, root, false).source, "unknown");

        fs::remove_file(root.join("install-stamp.json")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        let git = FakeGit::default();
        git.respond(
            &["rev-parse", "HEAD"],
            "abcdef1234567890abcdef1234567890abcdef12\n",
        );
        git.respond(&["branch", "--show-current"], "feature\n");
        git.respond(&["log", "-1", "--format=%ct", "HEAD"], "1700000000\n");
        git.respond(
            &["--no-optional-locks", "status", "--porcelain", "-uno"],
            " M file\n",
        );
        git.respond(
            &["tag", "--merged", "HEAD", "--list", "v[0-9]*"],
            "v0.19.0\nv2026.7.20\n",
        );
        git.respond(&["rev-list", "--count", "v0.19.0..HEAD"], "4\n");
        git.respond(&["rev-parse", "--short=7", "HEAD"], "abcdef1\n");
        let info = git_version_info(&git, root, false);
        assert_eq!(info.source, "git");
        assert_eq!(info.base_version, "0.19.0");
        assert_eq!(info.distance, Some(4));
        assert!(info.dirty);
        assert_eq!(info.derived_version, "0.19.0+4.gabcdef1.dirty");

        // Tagless checkout falls back to git.<sha>; CalVer-only uses pyproject version.
        let git = FakeGit::default();
        git.respond(
            &["rev-parse", "HEAD"],
            "abcdef1234567890abcdef1234567890abcdef12\n",
        );
        git.respond(&["branch", "--show-current"], "\n");
        git.respond(&["log", "-1", "--format=%ct", "HEAD"], "1700000000\n");
        git.respond(
            &["--no-optional-locks", "status", "--porcelain", "-uno"],
            "",
        );
        git.respond(&["tag", "--merged", "HEAD", "--list", "v[0-9]*"], "");
        git.respond(
            &[
                "describe",
                "--tags",
                "--long",
                "--match",
                "v2[0-9][0-9][0-9].*",
                "HEAD",
            ],
            "v2026.7.20-2-g1234567\n",
        );
        git.respond(
            &["show", "v2026.7.20:pyproject.toml"],
            "[project]\nversion = \"0.21.0\"\n",
        );
        git.respond(&["rev-list", "--count", "v0.21.0..HEAD"], "2\n");
        git.respond(&["rev-parse", "--short=7", "HEAD"], "abcdef1\n");
        let info = git_version_info(&git, root, false);
        assert_eq!(info.base_version, "0.21.0");
        assert_eq!(info.distance, Some(2));
        assert_eq!(info.display_version(), "0.21.0+2");

        let git = FakeGit::default();
        git.respond(
            &["rev-parse", "HEAD"],
            "abcdef1234567890abcdef1234567890abcdef12\n",
        );
        git.respond(&["branch", "--show-current"], "\n");
        git.respond(&["log", "-1", "--format=%ct", "HEAD"], "1700000000\n");
        git.respond(
            &["--no-optional-locks", "status", "--porcelain", "-uno"],
            "",
        );
        git.respond(&["tag", "--merged", "HEAD", "--list", "v[0-9]*"], "");
        git.respond(
            &[
                "describe",
                "--tags",
                "--long",
                "--match",
                "v2[0-9][0-9][0-9].*",
                "HEAD",
            ],
            "",
        );
        git.respond(&["rev-parse", "--short=7", "HEAD"], "abcdef1\n");
        let info = git_version_info(&git, root, false);
        assert_eq!(info.derived_version, "git.abcdef1");
        assert_eq!(info.display_version(), "git.abcdef1");
    }

    #[test]
    fn install_stamp_builds_ci_payload_and_commit_build_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = FakeGit::default();
        git.respond(
            &["rev-parse", "HEAD"],
            "abcdef1234567890abcdef1234567890abcdef12\n",
        );
        git.respond(&["rev-parse", "--abbrev-ref", "HEAD"], "main\n");
        git.respond(&["log", "-1", "--format=%ct", "HEAD"], "1700000000\n");
        git.respond(&["status", "--porcelain", "-uno"], "");
        let input = InstallStampInput {
            update_mechanism: "self".to_owned(),
            base_version: Some("0.19.0".to_owned()),
            built_at: "2026-01-01T00:00:00+00:00".to_owned(),
            ..Default::default()
        };
        let stamp = build_install_stamp(&git, root, &input).unwrap();
        assert_eq!(stamp["schemaVersion"], json!(2));
        assert_eq!(
            stamp["commit"],
            json!("abcdef1234567890abcdef1234567890abcdef12")
        );
        assert_eq!(stamp["branch"], json!("main"));
        assert_eq!(stamp["payload"], json!("bootstrap"));
        assert_eq!(stamp["tag"], Value::Null);
        assert_eq!(stamp["displayVersion"], json!("0.19.0"));
        assert_eq!(stamp["source"], json!("local"));

        let missing = build_install_stamp(
            &git,
            root,
            &InstallStampInput {
                update_mechanism: "self".to_owned(),
                built_at: "2026-01-01T00:00:00+00:00".to_owned(),
                ..Default::default()
            },
        );
        assert!(missing.is_err());

        let mut ci_input = input.clone();
        ci_input.ci_commit = Some("1111111111111111111111111111111111111111".to_owned());
        ci_input.ci_branch = Some("ci-branch".to_owned());
        ci_input.source = Some("ci".to_owned());
        let ci_stamp = build_install_stamp(&git, root, &ci_input).unwrap();
        assert_eq!(
            ci_stamp["commit"],
            json!("1111111111111111111111111111111111111111")
        );
        assert_eq!(ci_stamp["source"], json!("ci"));
        assert_eq!(ci_stamp["branch"], json!("ci-branch"));

        let mut bundle_input = input.clone();
        bundle_input.update_mechanism = "electron-updater".to_owned();
        bundle_input.payload_variant = Some("bundled".to_owned());
        bundle_input.payload_tag = Some("canary.20260101T120000Z-v0.19.0".to_owned());
        bundle_input.distribution = Some("desktop-app".to_owned());
        bundle_input.runtime_dir = Some("..".to_owned());
        let stamp = build_install_stamp(&git, root, &bundle_input).unwrap();
        assert_eq!(stamp["payload"], json!("bundled"));
        assert_eq!(stamp["tag"], json!("canary.20260101T120000Z-v0.19.0"));
        assert_eq!(stamp["runtimeDir"], json!(".."));
        bundle_input.payload_tag = None;
        assert!(build_install_stamp(&git, root, &bundle_input).is_err());

        let mut commit_build = input.clone();
        commit_build.commit_build = Some("abcdef1234567890abcdef1234567890abcdef12".to_owned());
        let stamp = build_install_stamp(&git, root, &commit_build).unwrap();
        assert_eq!(stamp["source"], json!("commit-build"));
        assert_eq!(stamp["updateMechanism"], json!("external"));

        let output = root.join("install-stamp.json");
        let _written = write_install_stamp(&git, root, &output, &input).unwrap();
        let reloaded: Value = serde_json::from_str(&fs::read_to_string(&output).unwrap()).unwrap();
        assert_eq!(
            reloaded["commit"],
            json!("abcdef1234567890abcdef1234567890abcdef12")
        );
        assert_eq!(reloaded["baseVersion"], json!("0.19.0"));
    }

    #[test]
    fn bootstrap_stamp_verification_reports_each_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let git = FakeGit::default();
        let commit = "abcdef1234567890abcdef1234567890abcdef12";
        git.respond(&["rev-parse", "HEAD"], &format!("{commit}\n"));
        git.respond(&["rev-parse", "--abbrev-ref", "HEAD"], "main\n");
        let stamp_path = dir.path().join(".hermes-bootstrap-complete");
        fs::write(
            &stamp_path,
            json!({
                "schemaVersion": 1,
                "pinnedCommit": commit,
                "pinnedBranch": "main",
                "completedAt": "2026-01-01T00:00:00+00:00"
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            repo.join("install-stamp.json"),
            json!({"commit": commit}).to_string(),
        )
        .unwrap();
        assert!(
            verify_bootstrap_stamp(&git, &stamp_path, &repo, Some(commit), Some("main"), true)
                .is_empty()
        );
        git.respond(&["rev-parse", "HEAD"], &format!("{commit}\n"));
        git.respond(&["rev-parse", "--abbrev-ref", "HEAD"], "main\n");
        let errors = verify_bootstrap_stamp(&git, &stamp_path, &repo, None, Some("other"), true);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("pinnedBranch"), "{errors:?}");

        fs::write(
            &stamp_path,
            json!({
                "schemaVersion": 2,
                "pinnedCommit": "not-a-sha",
                "pinnedBranch": "",
                "completedAt": "2026-01-01T00:00:00"
            })
            .to_string(),
        )
        .unwrap();
        // FakeGit responses are persistent, but the preceding call consumed none; the second verify
        // still reads HEAD/branch from the same fixtures.
        let errors = verify_bootstrap_stamp(&git, &stamp_path, &repo, Some(commit), None, true);
        assert!(
            errors.iter().any(|error| error.contains("schemaVersion")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("pinnedCommit")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("pinnedBranch")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("completedAt")),
            "{errors:?}"
        );
    }

    #[test]
    fn external_builder_stamping_rewrites_and_validates_versions() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path();
        fs::create_dir_all(tree.join("nix")).unwrap();
        fs::write(
            tree.join("nix/hermes-agent.nix"),
            "{\n  version ? \"0.0.0\",\n}\n",
        )
        .unwrap();
        let installer = tree.join("apps/bootstrap-installer/src-tauri");
        fs::create_dir_all(&installer).unwrap();
        fs::write(
            installer.join("tauri.conf.json"),
            "{\r\n  \"productName\": \"Hermes\",\r\n  \"version\": \"0.0.0\"\r\n}\r\n",
        )
        .unwrap();
        fs::write(
            installer.join("Cargo.toml"),
            "[package]\nname = \"hermes-setup\"\nversion = \"0.0.0\"\n",
        )
        .unwrap();
        let written = stamp_external_builders(tree, "0.22.0").unwrap();
        assert_eq!(written.len(), 3);
        assert!(
            fs::read_to_string(tree.join("nix/hermes-agent.nix"))
                .unwrap()
                .contains("version ? \"0.22.0\"")
        );
        assert!(
            fs::read_to_string(installer.join("tauri.conf.json"))
                .unwrap()
                .contains("\"version\": \"0.22.0\"")
        );
        assert!(
            fs::read_to_string(installer.join("tauri.conf.json"))
                .unwrap()
                .contains("\r\n")
        );
        assert!(
            fs::read_to_string(installer.join("Cargo.toml"))
                .unwrap()
                .contains("version = \"0.22.0\"")
        );
        fs::write(
            installer.join("tauri.conf.json"),
            "{\"version\":\"0.23.0\"}",
        )
        .unwrap();
        assert!(validate_bootstrap_version(&installer, "0.22.0").is_err());
    }
}
