//! Strict candidate release validation, assembly, transitions, checksums and Windows packaging
//! edges ported from `scripts/releases/stable.py`, `scripts/releases/{versioning,downloads}.py`,
//! `scripts/bundles/release_artifacts.py`, `scripts/bundles/msix_autoupdate.py`,
//! `scripts/releases/handoff.py` and `scripts/termux/deb_version.py`.
//!
//! All helpers are bounded to local files/receipts; no network or R2 access is performed.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Timelike, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::release_metadata::{
    TagKind, is_canary_tag, is_commit_tag, release_version, tag_core, tag_kind,
};

pub const ALL_TARGETS: [(&str, &str); 4] = [
    ("windows", "x64"),
    ("windows", "arm64"),
    ("macos", "arm64"),
    ("termux", "aarch64"),
];
pub const DESKTOP_TARGETS: [(&str, &str); 3] =
    [("macos", "arm64"), ("windows", "arm64"), ("windows", "x64")];
pub const SMOKE_JOBS: [(&str, &str, &str); 3] = [
    (
        "smoke-darwin-arm64",
        "macos/arm64",
        "macOS DMG + ZIP (arm64)",
    ),
    ("smoke-win32-arm64", "windows/arm64", "Windows MSIX (arm64)"),
    ("smoke-win32-x64", "windows/x64", "Windows MSIX (x64)"),
];
pub const RECEIPT_TARGETS: [(&str, &[&str]); 2] = [
    ("darwin-arm64", &["macos/arm64"]),
    ("win32-bundle", &["windows/x64", "windows/arm64"]),
];
pub const ALLOWED_BUNDLE_ENV: [&str; 5] = [
    "HERMES_HOME",
    "HERMES_DATA_DIR_SUFFIX",
    "HERMES_DESKTOP_USER_DATA_DIR",
    "HERMES_SHARED_AUTH_DIR",
    "HERMES_PREVIEW_FULL_CONNECTORS",
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static regex")
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::backup_archive::sha256_hex(bytes)
}

type StampedTag = (String, String);
type ReleaseTagParts = (String, String, Option<StampedTag>);

fn capture_release_tag(tag: &str) -> Result<ReleaseTagParts> {
    let re = regex(
        r"^(?:(?P<kind>canary|commit)\.(?P<ts>20\d{6}T\d{6}Z)-)?v(?P<major>0|[1-9]\d{0,2})\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)$",
    );
    let Some(captures) = re.captures(tag) else {
        bail!(
            "malformed release tag {tag:?}: expected v<MAJOR>.<MINOR>.<PATCH> or canary|commit.<UTC timestamp>-v<MAJOR>.<MINOR>.<PATCH>"
        );
    };
    let base = format!(
        "{}.{}.{}",
        &captures["major"], &captures["minor"], &captures["patch"]
    );
    let stamped = match (captures.name("kind"), captures.name("ts")) {
        (Some(kind), Some(ts)) => Some((kind.as_str().to_owned(), ts.as_str().to_owned())),
        _ => None,
    };
    Ok((base, tag.to_owned(), stamped))
}

/// `scripts/termux/deb_version.py::deb_version_for_tag`.
pub fn deb_version_for_tag(tag: &str) -> Result<String> {
    let (base, _raw, stamped) = capture_release_tag(tag)?;
    Ok(match stamped {
        None => format!("{base}-1"),
        Some((kind, ts)) => format!("{base}~{kind}.{ts}-1"),
    })
}

/// `scripts/termux/deb_version.py::release_version_for_tag`.
pub fn release_version_for_tag(tag: &str) -> Result<String> {
    let (base, _raw, stamped) = capture_release_tag(tag)?;
    Ok(match stamped {
        None => base,
        Some((kind, ts)) => format!("{base}+{kind}.{ts}"),
    })
}

/// `scripts/termux/deb_version.py::channel_for_tag`.
pub fn channel_for_tag(tag: &str) -> Result<&'static str> {
    let (_base, _raw, stamped) = capture_release_tag(tag)?;
    Ok(match stamped.map(|(kind, _)| kind).as_deref() {
        Some("canary") => "canary",
        Some("commit") => "commit",
        _ => "stable",
    })
}

/// Four-component Windows package version with 16-bit component bounds.
pub fn windows_version(value: &str) -> Result<[u64; 4]> {
    let re = regex(r"^\d+\.\d+\.\d+\.\d+$");
    if !re.is_match(value) {
        bail!("Windows package version must have four numeric components");
    }
    let mut parts = [0u64; 4];
    for (index, piece) in value.split('.').enumerate() {
        let number: u64 = piece
            .parse()
            .map_err(|_| anyhow::anyhow!("Windows package version exceeds 16 bits"))?;
        if number > 65535 {
            bail!("Windows package version exceeds 16 bits");
        }
        parts[index] = number;
    }
    Ok(parts)
}

/// Stable release package epoch -> `year.hour_of_year.second_of_hour.0`.
pub fn stable_windows_version(epoch: u64) -> Result<String> {
    let instant = DateTime::<Utc>::from_timestamp(epoch as i64, 0)
        .context("Stable release epoch is out of range")?;
    let start = DateTime::<Utc>::from_timestamp(
        Utc.with_ymd_and_hms(instant.year(), 1, 1, 0, 0, 0)
            .single()
            .context("invalid year start")?
            .timestamp(),
        0,
    )
    .context("invalid year start")?;
    let hour_of_year = (instant - start).num_days() * 24 + i64::from(instant.hour());
    let second_of_hour = i64::from(instant.minute()) * 60 + i64::from(instant.second());
    Ok(format!(
        "{}.{}.{}.0",
        instant.year(),
        hour_of_year,
        second_of_hour
    ))
}

/// Immutable UTC build timestamp encoded in a canary/commit tag.
pub fn stamped_epoch(tag: &str) -> Result<u64> {
    let stamp = if is_canary_tag(tag) {
        crate::release_metadata::canary_timestamp(tag)
    } else if is_commit_tag(tag) {
        crate::release_metadata::commit_timestamp(tag)
    } else {
        None
    };
    let stamp = stamp.context("Invalid canary release identity")?;
    let parsed = NaiveDateTime::parse_from_str(&stamp, "%Y%m%dT%H%M%SZ")
        .map_err(|_| anyhow::anyhow!("Invalid canary calendar timestamp: {stamp}"))?;
    if parsed.format("%Y%m%dT%H%M%SZ").to_string() != stamp {
        bail!("Invalid canary calendar timestamp");
    }
    let epoch = parsed.and_utc().timestamp();
    u64::try_from(epoch).context("Invalid canary calendar timestamp")
}

/// Canary package quad `yy.mmdd.hh.mmss`.
pub fn stamped_windows_version(tag: &str) -> Result<String> {
    let epoch = stamped_epoch(tag)?;
    let instant = DateTime::<Utc>::from_timestamp(epoch as i64, 0)
        .context("Invalid canary calendar timestamp")?;
    Ok(format!(
        "{}.{}.{}.{}",
        instant.year() % 100,
        instant.month() * 100 + instant.day(),
        instant.hour(),
        instant.minute() * 100 + instant.second()
    ))
}

pub fn canary_windows_version(tag: &str) -> Result<String> {
    if !is_canary_tag(tag) {
        bail!("Invalid canary release identity");
    }
    stamped_windows_version(tag)
}

pub fn release_windows_version(tag: &str, epoch: Option<u64>) -> Result<String> {
    if is_canary_tag(tag) || is_commit_tag(tag) {
        stamped_windows_version(tag)
    } else {
        stability_epoch(epoch)
    }
}

fn stability_epoch(epoch: Option<u64>) -> Result<String> {
    let epoch = epoch.context("Stable release epoch must be a non-negative integer")?;
    stable_windows_version(epoch)
}

fn require_sha40(commit: &str) -> Result<()> {
    if !regex(r"^[a-f0-9]{40}$").is_match(commit) {
        bail!("Invalid release payload identity");
    }
    Ok(())
}

/// Accepts stable tags, canary/commit stamped claims and exact 40-hex commits.
pub fn require_release_identity(tag: &str, commit: &str) -> Result<()> {
    let valid_tag = tag_kind(tag).is_some();
    if !valid_tag || require_sha40(commit).is_err() {
        bail!("Invalid release payload identity");
    }
    Ok(())
}

/// `stable.py::require_stable_identity` (only plain stable tags).
pub fn require_stable_identity(tag: &str, commit: &str) -> Result<()> {
    if tag_kind(tag) != Some(TagKind::Stable) || require_sha40(commit).is_err() {
        bail!("Invalid stable payload identity");
    }
    Ok(())
}

/// `stable.py::payload_version`.
pub fn payload_version(tag: &str) -> Result<String> {
    release_version(tag).context("Invalid release payload identity")
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn require_nonempty_string<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("missing or empty field: {key}"))
}

fn percent_decode(path: &str) -> Result<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                bail!("Invalid artifact path encoding");
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| anyhow::anyhow!("Invalid artifact path encoding"))?;
            let byte = u8::from_str_radix(hex, 16)
                .map_err(|_| anyhow::anyhow!("Invalid artifact path encoding"))?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| anyhow::anyhow!("Invalid artifact path encoding"))
}

#[derive(Clone, Debug)]
struct ParsedUrl {
    scheme: String,
    netloc: String,
    path: String,
    has_query: bool,
    has_fragment: bool,
    has_userinfo: bool,
}

fn parse_url(value: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = value.split_once("://")?;
    let (before_fragment, has_fragment) = match rest.split_once('#') {
        Some((left, _)) => (left, true),
        None => (rest, false),
    };
    let (before_query, has_query) = match before_fragment.split_once('?') {
        Some((left, _)) => (left, true),
        None => (before_fragment, false),
    };
    let (authority, path) = match before_query.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (before_query, String::new()),
    };
    let (has_userinfo, netloc) = match authority.rsplit_once('@') {
        Some((_, right)) => (true, right.to_owned()),
        None => (false, authority.to_owned()),
    };
    Some(ParsedUrl {
        scheme: scheme.to_ascii_lowercase(),
        netloc: netloc.to_ascii_lowercase(),
        path,
        has_query,
        has_fragment,
        has_userinfo,
    })
}

fn validate_public_base(public_base: &str) -> Result<ParsedUrl> {
    let parsed = parse_url(public_base).context("Invalid channel archive authority")?;
    let host = parsed
        .netloc
        .split(':')
        .next()
        .unwrap_or("")
        .trim_matches(['[', ']']);
    let loopback = host == "127.0.0.1" || host == "localhost" || host == "::1";
    if parsed.has_userinfo
        || parsed.has_query
        || parsed.has_fragment
        || parsed.netloc.is_empty()
        || (parsed.scheme != "https" && !(parsed.scheme == "http" && loopback))
    {
        bail!("Invalid channel archive authority");
    }
    Ok(parsed)
}

fn validate_package_platform_row(
    item: &Map<String, Value>,
    tag: &str,
    expected_windows_version: &str,
    url: &ParsedUrl,
) -> Result<()> {
    let legacy = item
        .get("legacyCommitBuild")
        .is_some_and(|value| value == &Value::Bool(true));
    if legacy && !is_commit_tag(tag) {
        bail!("Legacy commit build metadata is only allowed for commit claims");
    }
    let core = tag_core(tag);
    let platform = item
        .get("platform")
        .and_then(Value::as_str)
        .context("Candidate package is missing platform")?;
    match platform {
        "windows" => {
            let version = item.get("version").and_then(Value::as_str).unwrap_or("");
            let executable = item.get("executableVersion").and_then(Value::as_str);
            if legacy {
                let core = core
                    .as_deref()
                    .context("Invalid release payload identity")?;
                let expected_quad = format!("{core}.0");
                if version != expected_quad
                    || !matches!(executable, Some(value) if value == core || value == expected_quad)
                {
                    bail!("Windows legacy commit candidate version differs from the claim core");
                }
            } else if version != expected_windows_version
                || executable != Some(expected_windows_version)
            {
                bail!("Windows candidate version differs from the admitted release epoch");
            }
            windows_version(version)?;
            let publisher = item.get("publisher").and_then(Value::as_str).unwrap_or("");
            let application = item
                .get("applicationId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if publisher.is_empty() || application.is_empty() || !url.path.ends_with(".msixbundle")
            {
                bail!("Windows candidate needs publisher, applicationId and MSIX bundle");
            }
        }
        "macos" => {
            let expected_mac = if legacy {
                core.clone().context("Invalid release payload identity")?
            } else {
                payload_version(tag)?
            };
            let version = item.get("version").and_then(Value::as_str).unwrap_or("");
            let team = item.get("teamId").and_then(Value::as_str).unwrap_or("");
            if version != expected_mac
                || !regex(r"^[A-Z0-9]{10}$").is_match(team)
                || !url.path.ends_with(".zip")
            {
                bail!("macOS candidate needs matching version, signing team and app ZIP");
            }
        }
        _ => {
            let expected_deb = if legacy {
                let core = core
                    .as_deref()
                    .context("Invalid release payload identity")?;
                let commit = item.get("commit").and_then(Value::as_str).unwrap_or("");
                format!("{core}+commit{}", &commit[..commit.len().min(12)])
            } else {
                deb_version_for_tag(tag)?
            };
            if item.get("version").and_then(Value::as_str) != Some(expected_deb.as_str()) {
                bail!("Termux candidate version differs from the admitted release");
            }
        }
    }
    Ok(())
}

fn is_candidate_metadata(name: &str) -> bool {
    name.starts_with("metadata-") || name == "windows-autoupdate.json"
}

fn validated_rows(
    manifest: &Value,
    tag: &str,
    commit: &str,
    public_base: &str,
    release_epoch: Option<u64>,
    archive: &str,
) -> Result<BTreeMap<String, Value>> {
    require_release_identity(tag, commit)?;
    let object = manifest
        .as_object()
        .context("Candidate manifest top level is not an object")?;
    if object.get("schema").and_then(Value::as_u64) != Some(2)
        || object.get("tag").and_then(Value::as_str) != Some(tag)
        || object.get("commit").and_then(Value::as_str) != Some(commit)
        || !object.get("packages").is_some_and(Value::is_array)
    {
        bail!("Candidate manifest does not match release identity");
    }
    if object.get("archive").and_then(Value::as_str) != Some(archive) {
        bail!("Candidate manifest names a different release archive");
    }
    let admitted_epoch = object.get("releaseEpoch").and_then(Value::as_u64);
    if let Some(expected) = release_epoch
        && admitted_epoch != Some(expected)
    {
        bail!("Candidate release epoch differs from the admitted claim");
    }
    let expected_windows_version = release_windows_version(tag, admitted_epoch)?;
    let base = validate_public_base(public_base)?;
    let prefix_path = format!(
        "{}/releases/tag/{archive}/",
        if base.path == "/" { "" } else { &base.path }
    );
    let mut rows = BTreeMap::new();
    for item in object
        .get("packages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let item = item.as_object().context("Invalid candidate package row")?;
        let platform = item.get("platform").and_then(Value::as_str).unwrap_or("");
        let arch = item.get("arch").and_then(Value::as_str).unwrap_or("");
        let target = format!("{platform}/{arch}");
        if !ALL_TARGETS
            .iter()
            .any(|(known_platform, known_arch)| *known_platform == platform && *known_arch == arch)
            || rows.contains_key(&target)
            || item.get("tag").and_then(Value::as_str) != Some(tag)
            || item.get("commit").and_then(Value::as_str) != Some(commit)
        {
            bail!("Invalid or duplicate candidate target: {target}");
        }
        let artifact = item
            .get("artifact")
            .and_then(Value::as_object)
            .context("Candidate package row is missing artifact")?;
        let raw_url = artifact.get("url").and_then(Value::as_str).unwrap_or("");
        let url = parse_url(raw_url).context("Invalid artifact URL or digest")?;
        let decoded = percent_decode(&url.path)?;
        if decoded.split('/').any(|part| part == "." || part == "..")
            || decoded.contains('\\')
            || decoded.contains('%')
        {
            bail!("Invalid artifact path encoding");
        }
        if url.scheme != base.scheme
            || url.netloc != base.netloc
            || !url.path.starts_with(&prefix_path)
            || url.has_query
            || url.has_fragment
            || url.has_userinfo
        {
            bail!("Candidate package is outside its immutable tag archive: {target}");
        }
        let sha = artifact.get("sha256").and_then(Value::as_str).unwrap_or("");
        if !regex(r"^[a-f0-9]{64}$").is_match(sha) || !truthy(item.get("identity")) {
            bail!("Invalid candidate digest or identity: {target}");
        }
        validate_package_platform_row(item, tag, &expected_windows_version, &url)?;
        rows.insert(target, Value::Object(item.clone()));
    }
    Ok(rows)
}

/// `stable.py::require_success` over a GitHub `needs`-shaped object.
pub fn require_success(needs: &Value, required: &[String]) -> Result<()> {
    if required.is_empty() {
        bail!("Invalid required-job list");
    }
    let unique: BTreeSet<&String> = required.iter().collect();
    if unique.len() != required.len() {
        bail!("Invalid required-job list");
    }
    let failures: Vec<String> = required
        .iter()
        .filter_map(|name| {
            let result = needs
                .get(name)
                .and_then(|row| row.get("result"))
                .and_then(Value::as_str)
                .unwrap_or("missing");
            (result != "success").then(|| format!("{name}={result}"))
        })
        .collect();
    if !failures.is_empty() {
        bail!("Release blocked: {}", failures.join(", "));
    }
    Ok(())
}

/// `stable.py::accepted_smoke_results`.
pub fn accepted_smoke_results(needs: &Value, absent: &BTreeSet<String>) -> Result<Value> {
    let object = needs
        .as_object()
        .context("Candidate smoke results must be a job-result object")?;
    let mut results = Map::new();
    for (job, _target, _label) in SMOKE_JOBS {
        let result = object
            .get(job)
            .and_then(Value::as_object)
            .and_then(|row| row.get("result"))
            .cloned()
            .unwrap_or(Value::Null);
        results.insert(job.to_owned(), json!({ "result": result }));
    }
    let values: BTreeSet<Option<&str>> = results
        .values()
        .map(|row| row.get("result").and_then(Value::as_str))
        .collect();
    if values != BTreeSet::from([Some("skipped")]) {
        let built: Vec<String> = SMOKE_JOBS
            .iter()
            .filter(|(_, target, _)| !absent.contains(*target))
            .map(|(job, _, _)| (*job).to_owned())
            .collect();
        require_success(&Value::Object(results.clone()), &built)?;
        let mut unbuilt = Vec::new();
        for (job, target, _) in SMOKE_JOBS {
            if absent.contains(target) {
                let result = results
                    .get(job)
                    .and_then(|row| row.get("result"))
                    .and_then(Value::as_str)
                    .unwrap_or("missing");
                if result != "skipped" {
                    unbuilt.push(format!("{job}={result}"));
                }
            }
        }
        if !unbuilt.is_empty() {
            bail!(
                "Smoke results name targets this release did not build: {}",
                unbuilt.join(", ")
            );
        }
    }
    Ok(Value::Object(results))
}

/// Strict candidate manifest validation (`stable.py::validate_candidates`).
pub fn validate_candidates(
    manifest: &Value,
    tag: &str,
    commit: &str,
    public_base: &str,
    release_epoch: Option<u64>,
    archive: &str,
) -> Result<BTreeMap<String, Value>> {
    let rows = validated_rows(manifest, tag, commit, public_base, release_epoch, archive)?;
    let has_files = manifest
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| !files.is_empty());
    if rows.is_empty() && !has_files {
        bail!("Candidate manifest has no packages");
    }
    let absent: BTreeSet<String> = ALL_TARGETS
        .iter()
        .filter(|(platform, arch)| !rows.contains_key(&format!("{platform}/{arch}")))
        .map(|(platform, arch)| format!("{platform}/{arch}"))
        .collect();
    let smoke = manifest
        .get("smoke_results")
        .cloned()
        .unwrap_or(Value::Null);
    accepted_smoke_results(&smoke, &absent)?;
    Ok(rows)
}

/// Strict receipt validation (`stable.py::validate_receipt`): exactly that group's rows.
pub fn validate_receipt(
    manifest: &Value,
    receipt: &str,
    tag: &str,
    commit: &str,
    public_base: &str,
    release_epoch: Option<u64>,
    archive: &str,
) -> Result<BTreeMap<String, Value>> {
    let Some((_name, targets)) = RECEIPT_TARGETS.iter().find(|(name, _)| *name == receipt) else {
        bail!("Unknown receipt: {receipt}");
    };
    let rows = validated_rows(manifest, tag, commit, public_base, release_epoch, archive)?;
    let expected: BTreeSet<String> = targets.iter().map(|target| (*target).to_owned()).collect();
    let present: BTreeSet<String> = rows.keys().cloned().collect();
    if present != expected {
        bail!(
            "Receipt {receipt} requires exactly {} and nothing else",
            targets.join(", ")
        );
    }
    Ok(rows)
}

fn transition_row(target: &str, left: &Value, right: &Value) -> Result<Value> {
    let left_object = left.as_object().context("Invalid candidate package row")?;
    let right_object = right.as_object().context("Invalid candidate package row")?;
    if left_object.get("identity") != right_object.get("identity")
        || left_object.get("commit") == right_object.get("commit")
        || left_object
            .get("artifact")
            .and_then(|artifact| artifact.get("sha256"))
            == right_object
                .get("artifact")
                .and_then(|artifact| artifact.get("sha256"))
    {
        bail!("Update must preserve package identity and change the build");
    }
    let platform = right_object
        .get("platform")
        .and_then(Value::as_str)
        .context("Invalid candidate package row")?;
    let newer = if platform == "windows" {
        if (
            left_object.get("publisher"),
            left_object.get("applicationId"),
        ) != (
            right_object.get("publisher"),
            right_object.get("applicationId"),
        ) {
            bail!("Update must preserve publisher and applicationId");
        }
        let left_version = windows_version(
            left_object
                .get("version")
                .and_then(Value::as_str)
                .context("Invalid candidate package version")?,
        )?;
        let right_version = windows_version(
            right_object
                .get("version")
                .and_then(Value::as_str)
                .context("Invalid candidate package version")?,
        )?;
        right_version > left_version
    } else {
        if left_object.get("teamId") != right_object.get("teamId") {
            bail!("Update must preserve signing team");
        }
        let parse = |value: &Value| -> Result<Vec<u64>> {
            let text = value
                .as_str()
                .context("Invalid candidate package version")?;
            text.split('.')
                .map(|part| {
                    part.parse::<u64>()
                        .map_err(|_| anyhow::anyhow!("Invalid candidate package version"))
                })
                .collect()
        };
        parse(right_object.get("version").unwrap_or(&Value::Null))?
            > parse(left_object.get("version").unwrap_or(&Value::Null))?
    };
    if !newer {
        bail!("New package version must increase");
    }
    Ok(json!({
        "target": target.replace('/', "-"),
        "transition": {
            "schema": 1,
            "platform": right_object.get("platform"),
            "arch": right_object.get("arch"),
            "old": left,
            "new": right,
        }
    }))
}

fn manifest_identity(manifest: &Value) -> Result<(String, String, String)> {
    let object = manifest
        .as_object()
        .context("Candidate manifest top level is not an object")?;
    let tag = object
        .get("tag")
        .and_then(Value::as_str)
        .context("Candidate manifest is missing tag")?
        .to_owned();
    let commit = object
        .get("commit")
        .and_then(Value::as_str)
        .context("Candidate manifest is missing commit")?
        .to_owned();
    let archive = object
        .get("archive")
        .and_then(Value::as_str)
        .context("Candidate manifest is missing archive")?
        .to_owned();
    Ok((tag, commit, archive))
}

fn validate_candidate_with_own_identity(
    manifest: &Value,
    public_base: &str,
) -> Result<BTreeMap<String, Value>> {
    let (tag, commit, archive) = manifest_identity(manifest)?;
    let epoch = manifest.get("releaseEpoch").and_then(Value::as_u64);
    validate_candidates(manifest, &tag, &commit, public_base, epoch, &archive)
}

/// `stable.py::plan_transitions`: package transitions for shared desktop targets.
pub fn plan_transitions(
    previous: &Value,
    candidate: &Value,
    public_base: &str,
) -> Result<Vec<Value>> {
    let old = validate_candidate_with_own_identity(previous, public_base)?;
    let new = validate_candidate_with_own_identity(candidate, public_base)?;
    let mut transitions = Vec::new();
    for (platform, arch) in DESKTOP_TARGETS {
        let target = format!("{platform}/{arch}");
        if let (Some(left), Some(right)) = (old.get(&target), new.get(&target)) {
            transitions.push(transition_row(&target, left, right)?);
        }
    }
    Ok(transitions)
}

/// `stable.py::baseline_covers`.
pub fn baseline_covers(previous: &Value, receipt: &str, public_base: &str) -> Result<bool> {
    let Some((_name, targets)) = RECEIPT_TARGETS.iter().find(|(name, _)| *name == receipt) else {
        bail!("Unknown receipt: {receipt}");
    };
    let old = validate_candidate_with_own_identity(previous, public_base)?;
    Ok(targets.iter().all(|target| old.contains_key(*target)))
}

/// `stable.py::plan_receipt_transitions`.
pub fn plan_receipt_transitions(
    previous: &Value,
    receipt_manifest: &Value,
    receipt: &str,
    public_base: &str,
) -> Result<Vec<Value>> {
    let Some((_name, targets)) = RECEIPT_TARGETS.iter().find(|(name, _)| *name == receipt) else {
        bail!("Unknown receipt: {receipt}");
    };
    let old = validate_candidate_with_own_identity(previous, public_base)?;
    let (tag, commit, archive) = manifest_identity(receipt_manifest)?;
    let epoch = receipt_manifest.get("releaseEpoch").and_then(Value::as_u64);
    let new = validate_receipt(
        receipt_manifest,
        receipt,
        &tag,
        &commit,
        public_base,
        epoch,
        &archive,
    )?;
    let mut transitions = Vec::new();
    for target in *targets {
        let left = old
            .get(*target)
            .with_context(|| format!("Missing baseline target: {target}"))?;
        let right = new
            .get(*target)
            .with_context(|| format!("Missing candidate target: {target}"))?;
        transitions.push(transition_row(target, left, right)?);
    }
    Ok(transitions)
}

/// Validate a bundle environment mapping (`scripts/releases/bundle_env.py`).
pub fn validate_bundle_env(value: &Value) -> Result<BTreeMap<String, Option<String>>> {
    let object = value
        .as_object()
        .context("Bundle environment must be a JSON object")?;
    let mut out = BTreeMap::new();
    for (key, item) in object {
        if !ALLOWED_BUNDLE_ENV.contains(&key.as_str()) {
            bail!("Bundle environment name is not permitted: {key}");
        }
        let value = match item {
            Value::Null => None,
            Value::String(text) if !text.contains('\0') => Some(text.clone()),
            _ => bail!("Bundle environment value for {key} must be a string without NUL or null"),
        };
        out.insert(key.clone(), value);
    }
    Ok(out)
}

/// `--bundle-env NAME=VALUE` / `--bundle-unset NAME` assignment parsing.
pub fn parse_bundle_env_assignments(
    assignments: &[String],
    unset: &[String],
) -> Result<BTreeMap<String, Option<String>>> {
    let mut values: BTreeMap<String, Option<String>> = BTreeMap::new();
    for assignment in assignments {
        let Some((key, value)) = assignment.split_once('=') else {
            bail!("--bundle-env requires NAME=VALUE");
        };
        if values.contains_key(key) {
            bail!("Duplicate bundle environment name: {key}");
        }
        values.insert(key.to_owned(), Some(value.to_owned()));
    }
    for key in unset {
        if values.contains_key(key) {
            bail!("Duplicate bundle environment name: {key}");
        }
        values.insert(key.clone(), None);
    }
    let mut object = Map::new();
    for (key, value) in &values {
        object.insert(
            key.clone(),
            value
                .as_ref()
                .map_or(Value::Null, |value| Value::String(value.clone())),
        );
    }
    validate_bundle_env(&Value::Object(object))
}

/// `r2.channel_for_tag`: commit builds publish to no channel.
pub fn channel_for_release_tag(tag: &str) -> Result<&'static str> {
    if is_commit_tag(tag) {
        bail!("Commit builds publish to no release channel: {tag:?}");
    }
    if release_version(tag).is_none() {
        bail!("Not a release tag: {tag:?}");
    }
    Ok(if is_canary_tag(tag) {
        "canary"
    } else {
        "stable"
    })
}

/// `r2.staging_key_for`.
pub fn staging_key_for(archive: &str, filename: &str) -> String {
    format!("releases/tag/{archive}/{filename}")
}

/// `r2.public_url_for` (segment-preserving percent-encoding of non-unreserved bytes).
pub fn public_url_for(base_url: &str, key: &str) -> String {
    let mut encoded = String::new();
    for byte in key.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '/' | '-' | '_' | '.' | '~') {
            encoded.push(ch);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{}/{}", base_url.trim_end_matches('/'), encoded)
}

/// Safe relative artifact path validation (`r2.relative_artifact_path`).
pub fn relative_artifact_path(value: &str) -> Result<String> {
    let reserved = |name: &str| {
        let stem = name
            .split('.')
            .next()
            .unwrap_or(name)
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
    };
    if value.is_empty()
        || value.starts_with('/')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || value
            .chars()
            .any(|ch| matches!(ch, '\\' | ':' | '%' | '?' | '#') || (ch as u32) < 32)
        || value
            .split('/')
            .any(|part| reserved(part) || part.ends_with('.') || part.ends_with(' '))
    {
        bail!("Invalid release artifact path");
    }
    Ok(value.to_owned())
}

/// Validate one release handoff receipt body (`handoff.py::validate_receipt_files`).
pub fn validate_receipt_files(receipt: &Value) -> Result<Vec<Value>> {
    let files = receipt
        .get("files")
        .and_then(Value::as_array)
        .filter(|files| !files.is_empty())
        .context("No files in release handoff")?;
    let mut seen = BTreeSet::new();
    for row in files {
        let row = row.as_object().context("Invalid release file receipt")?;
        let path = relative_artifact_path(
            row.get("path")
                .and_then(Value::as_str)
                .context("Invalid release file receipt")?,
        )?;
        if !seen.insert(path.to_lowercase()) {
            bail!("Duplicate release artifact path");
        }
        let size = row.get("size").and_then(Value::as_u64);
        let sha = row.get("sha256").and_then(Value::as_str).unwrap_or("");
        if size.is_none() || !regex(r"^[a-f0-9]{64}$").is_match(sha) {
            bail!("Invalid release file size or digest");
        }
    }
    Ok(files.clone())
}

/// Validate a schema-1 tagged handoff receipt (`handoff.py::validate_receipt`).
pub fn validate_handoff_receipt(
    receipt: &Value,
    tag: &str,
    commit: &str,
    name: &str,
) -> Result<Vec<Value>> {
    require_release_identity(tag, commit)?;
    let object = receipt
        .as_object()
        .context("Release handoff identity mismatch")?;
    if object.get("schema").and_then(Value::as_u64) != Some(1)
        || object.get("tag").and_then(Value::as_str) != Some(tag)
        || object.get("commit").and_then(Value::as_str) != Some(commit)
        || object.get("name").and_then(Value::as_str) != Some(name)
    {
        bail!("Release handoff identity mismatch");
    }
    validate_receipt_files(receipt)
}

/// Validate a schema-2 tagless commit handoff receipt.
pub fn validate_commit_receipt(receipt: &Value, commit: &str, name: &str) -> Result<Vec<Value>> {
    require_sha40(commit)?;
    if !regex(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").is_match(name) {
        bail!("Invalid commit handoff identity");
    }
    let object = receipt
        .as_object()
        .context("Commit handoff identity mismatch")?;
    if object.get("schema").and_then(Value::as_u64) != Some(2)
        || object.get("commit").and_then(Value::as_str) != Some(commit)
        || object.get("name").and_then(Value::as_str) != Some(name)
        || object.contains_key("tag")
    {
        bail!("Commit handoff identity mismatch");
    }
    validate_receipt_files(receipt)
}

fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn simple_glob_match(pattern: &str, name: &str) -> bool {
    let mut regex_text = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => regex_text.push_str(".*"),
            '?' => regex_text.push('.'),
            other => regex_text.push_str(&regex::escape(&other.to_string())),
        }
    }
    regex_text.push('$');
    regex(&regex_text).is_match(name)
}

/// Bounded local handoff staging (`handoff.py::stage`): bind selected local files to a
/// schema-1 receipt, rejecting symlinks/escapes and hashing each file.
pub fn stage_handoff_receipt(
    root: &Path,
    tag: &str,
    commit: &str,
    name: &str,
    includes: &[String],
) -> Result<Value> {
    if !regex(r"^[a-z0-9]+(?:-[a-z0-9]+)*$").is_match(name) {
        bail!("Invalid release handoff identity");
    }
    require_release_identity(tag, commit)?;
    let canonical_root =
        fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?;
    let mut selected: BTreeMap<String, std::path::PathBuf> = BTreeMap::new();
    for pattern in includes {
        let mut matched = Vec::new();
        for entry in fs::read_dir(&canonical_root)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(&canonical_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if simple_glob_match(pattern, &relative) && path.is_file() {
                matched.push((relative.clone(), path));
            }
        }
        if matched.is_empty() {
            bail!("No files match release handoff pattern: {pattern}");
        }
        for (relative, path) in matched {
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                bail!("Release artifact path escapes its build root");
            }
            let resolved = fs::canonicalize(&path)?;
            if !resolved.starts_with(&canonical_root) {
                bail!("Release artifact path escapes its build root");
            }
            relative_artifact_path(&relative)?;
            selected.insert(relative, resolved);
        }
    }
    let mut files = Vec::new();
    for (relative, path) in selected {
        let metadata = fs::metadata(&path)?;
        files.push(json!({
            "path": relative,
            "size": metadata.len(),
            "sha256": sha256_file(&path)?,
        }));
    }
    let receipt = json!({
        "schema": 1,
        "tag": tag,
        "commit": commit,
        "name": name,
        "files": files,
    });
    validate_handoff_receipt(&receipt, tag, commit, name)?;
    let path = root.join(format!("handoff-{name}.json"));
    let mut text = serde_json::to_string_pretty(&receipt)?;
    text.push('\n');
    fs::write(path, text)?;
    Ok(receipt)
}

/// Select the universal out-of-store `.msixbundle` and any per-arch bundle pair.
pub fn select_windows_bundles(names: &[String]) -> Result<(String, BTreeMap<String, String>)> {
    let mut universal = Vec::new();
    let mut by_arch: BTreeMap<&str, Vec<String>> =
        BTreeMap::from([("x64", Vec::new()), ("arm64", Vec::new())]);
    for name in names {
        if !name.ends_with(".msixbundle") || name.starts_with("Store-") {
            continue;
        }
        if name.ends_with("-win.msixbundle") {
            universal.push(name.clone());
        } else if name.ends_with("-win-x64.msixbundle") {
            by_arch.get_mut("x64").unwrap().push(name.clone());
        } else if name.ends_with("-win-arm64.msixbundle") {
            by_arch.get_mut("arm64").unwrap().push(name.clone());
        } else {
            bail!("Unrecognized Windows bundle filename: {name}");
        }
    }
    if universal.len() != 1 {
        bail!("Expected one universal bundle, found {universal:?}");
    }
    if by_arch["x64"].is_empty() && by_arch["arm64"].is_empty() {
        return Ok((universal.remove(0), BTreeMap::new()));
    }
    if by_arch["x64"].len() != 1 || by_arch["arm64"].len() != 1 {
        bail!("Incomplete per-arch Windows bundles (expected both x64 and arm64): {by_arch:?}");
    }
    let mut result = BTreeMap::new();
    result.insert("x64".to_owned(), by_arch["x64"][0].clone());
    result.insert("arm64".to_owned(), by_arch["arm64"][0].clone());
    Ok((universal.remove(0), result))
}

fn xml_attr(xml: &str, tag: &str, attr: &str) -> Option<String> {
    let tag_re = regex(&format!(
        r"<(?:[A-Za-z0-9_]+:)?\b{}\b([^>]*)>",
        regex::escape(tag)
    ));
    let captures = tag_re.captures(xml)?;
    let attrs = &captures[1];
    let attr_re = regex(&format!(
        r#"\b{}\s*=\s*(?:"([^"]*)"|'([^']*)')"#,
        regex::escape(attr)
    ));
    let value = attr_re.captures(attrs)?;
    Some(
        value
            .get(1)
            .or_else(|| value.get(2))
            .map(|m| m.as_str())
            .unwrap_or("")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&"),
    )
}

fn parse_bundle_manifest(bundle_bytes: &[u8]) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let entries = crate::backup_archive::decode_zip_entries(bundle_bytes)
        .context("read MSIX bundle archive")?;
    let manifest = entries
        .get("AppxMetadata/AppxBundleManifest.xml")
        .context("MSIX bundle is missing AppxMetadata/AppxBundleManifest.xml")?;
    let xml = std::str::from_utf8(&manifest.data).context("bundle manifest is not UTF-8")?;
    let identity = BTreeMap::from([
        (
            "identity".to_owned(),
            xml_attr(xml, "Identity", "Name").unwrap_or_default(),
        ),
        (
            "publisher".to_owned(),
            xml_attr(xml, "Identity", "Publisher").unwrap_or_default(),
        ),
        (
            "version".to_owned(),
            xml_attr(xml, "Identity", "Version").unwrap_or_default(),
        ),
    ]);
    if identity.values().any(|value| value.is_empty()) {
        bail!("bundle manifest is missing Identity");
    }
    let package_re = regex(r"<(?:[A-Za-z0-9_]+:)?Package\b([^>]*)>");
    let attr_re = regex(r#"\b([A-Za-z0-9_]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#);
    let mut arches = Vec::new();
    for captures in package_re.captures_iter(xml) {
        let attrs = &captures[1];
        let mut parsed = BTreeMap::new();
        for entry in attr_re.captures_iter(attrs) {
            let value = entry
                .get(2)
                .or_else(|| entry.get(3))
                .map(|m| m.as_str())
                .unwrap_or("");
            parsed.insert(entry[1].to_owned(), value.to_owned());
        }
        if parsed.get("Type").map(String::as_str) == Some("application") {
            arches.push(parsed.get("Architecture").cloned().unwrap_or_default());
        }
    }
    arches.sort();
    Ok((identity, arches))
}

fn row_string(row: &Value, key: &str) -> Result<String> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .with_context(|| format!("package row is missing {key}"))
}

/// Verify a per-architecture `.msixbundle` identity and single application architecture.
pub fn validate_windows_arch_bundle(bundle_bytes: &[u8], row: &Value) -> Result<()> {
    let (identity, arches) = parse_bundle_manifest(bundle_bytes)?;
    for (attr, field) in [
        ("identity", "identity"),
        ("publisher", "publisher"),
        ("version", "version"),
    ] {
        if Some(row_string(row, field)?.as_str()) != identity.get(attr).map(String::as_str) {
            bail!("Per-arch bundle identity does not match its package");
        }
    }
    let arch = row_string(row, "arch")?;
    if arches != vec![arch.clone()] {
        bail!("Per-arch bundle architecture mismatch: expected [{arch}], found {arches:?}");
    }
    Ok(())
}

/// Verify the universal Windows `.msixbundle` against both architecture package rows.
pub fn validate_windows_bundle(bundle_bytes: &[u8], windows: &[Value]) -> Result<()> {
    let mut arches: Vec<String> = Vec::new();
    for row in windows {
        arches.push(row_string(row, "arch")?);
    }
    arches.sort();
    if arches != ["arm64", "x64"] {
        bail!("Windows metadata must include both architectures");
    }
    let mut shared: BTreeMap<&str, String> = BTreeMap::new();
    for field in ["identity", "publisher", "version", "applicationId"] {
        let first = row_string(&windows[0], field)?;
        if windows[1..]
            .iter()
            .any(|row| row_string(row, field).as_deref().ok() != Some(first.as_str()))
        {
            bail!("Windows packages disagree on {field}");
        }
        shared.insert(field, first);
    }
    let (identity, manifest_arches) = parse_bundle_manifest(bundle_bytes)?;
    for (attr, field) in [
        ("identity", "identity"),
        ("publisher", "publisher"),
        ("version", "version"),
    ] {
        if Some(shared[field].as_str()) != identity.get(attr).map(String::as_str) {
            bail!("Universal bundle identity does not match its packages");
        }
    }
    if manifest_arches != ["arm64", "x64"] {
        bail!("Universal bundle must cover both architectures");
    }
    Ok(())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Serialize an App Installer descriptor (`release_artifacts.write_appinstaller`).
pub fn render_appinstaller(
    identity: &str,
    publisher: &str,
    version: &str,
    self_uri: &str,
    artifact_uri: &str,
    update_policy: &str,
) -> Result<String> {
    if identity.is_empty()
        || publisher.is_empty()
        || version.is_empty()
        || self_uri.is_empty()
        || artifact_uri.is_empty()
    {
        bail!("Explicit identity, publisher, version, self URI and artifact URI are required");
    }
    if update_policy != "automatic" && update_policy != "pinned" {
        bail!("Unknown App Installer update policy");
    }
    let ns = "http://schemas.microsoft.com/appx/appinstaller/2017/2";
    let settings = if update_policy == "automatic" {
        "<UpdateSettings><OnLaunch HoursBetweenUpdateChecks=\"12\" /></UpdateSettings>".to_owned()
    } else {
        String::new()
    };
    Ok(format!(
        "<?xml version='1.0' encoding='utf-8'?>\n<AppInstaller xmlns=\"{ns}\" Uri=\"{}\" Version=\"{}\"><MainBundle Name=\"{}\" Publisher=\"{}\" Version=\"{}\" Uri=\"{}\" />{settings}</AppInstaller>",
        xml_escape(self_uri),
        xml_escape(version),
        xml_escape(identity),
        xml_escape(publisher),
        xml_escape(version),
        xml_escape(artifact_uri),
    ))
}

/// Write an App Installer descriptor to `out`, creating parent directories.
pub fn write_appinstaller(
    out: &Path,
    identity: &str,
    publisher: &str,
    version: &str,
    self_uri: &str,
    artifact_uri: &str,
    update_policy: &str,
) -> Result<()> {
    let text = render_appinstaller(
        identity,
        publisher,
        version,
        self_uri,
        artifact_uri,
        update_policy,
    )?;
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(out, text)?;
    Ok(())
}

/// Parse an App Installer descriptor into the fields consumers verify.
pub fn parse_appinstaller(text: &str) -> Result<Value> {
    let ns = "http://schemas.microsoft.com/appx/appinstaller/2017/2";
    let root_re = regex(r"<(?:[A-Za-z0-9_]+:)?AppInstaller\b([^>]*)>");
    let root = root_re
        .captures(text)
        .context("Invalid App Installer descriptor")?;
    let root_attrs = &root[1];
    if !root_attrs.contains(&format!("xmlns=\"{ns}\""))
        && !root_attrs.contains(&format!("xmlns='{ns}'"))
    {
        bail!("Invalid App Installer descriptor");
    }
    let uri = xml_attr(text, "AppInstaller", "Uri").context("Invalid App Installer descriptor")?;
    let version =
        xml_attr(text, "AppInstaller", "Version").context("Invalid App Installer descriptor")?;
    let main = xml_attr(text, "MainBundle", "Name").context("Invalid App Installer descriptor")?;
    let publisher =
        xml_attr(text, "MainBundle", "Publisher").context("Invalid App Installer descriptor")?;
    let main_version =
        xml_attr(text, "MainBundle", "Version").context("Invalid App Installer descriptor")?;
    let artifact =
        xml_attr(text, "MainBundle", "Uri").context("Invalid App Installer descriptor")?;
    let on_launch = regex(r"<(?:[A-Za-z0-9_]+:)?OnLaunch\b").is_match(text);
    Ok(json!({
        "uri": uri,
        "version": version,
        "mainBundle": {"name": main, "publisher": publisher, "version": main_version, "uri": artifact},
        "onLaunch": on_launch,
    }))
}

/// Recursively-ish deterministic canonical JSON with sorted keys and compact separators plus
/// trailing newline (`release_channels.canonical_json`).
pub fn canonical_json_bytes(value: &Value) -> Result<Vec<u8>> {
    let mut sorted = value.clone();
    sort_json(&mut sorted);
    let mut text = serde_json::to_string(&sorted)?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn sort_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let old = std::mem::take(map);
            let mut entries: Vec<(String, Value)> = old.into_iter().collect();
            entries.sort_by_key(|entry| entry.0.clone());
            for (key, mut item) in entries {
                sort_json(&mut item);
                map.insert(key, item);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(sort_json),
        _ => {}
    }
}

/// SHA-256 of the canonical candidate manifest bytes (pins the manifest receipt in final tags).
pub fn manifest_digest(manifest: &Value) -> Result<String> {
    Ok(sha256_hex(&canonical_json_bytes(manifest)?))
}

/// Verify a pinned candidate manifest digest.
pub fn verify_manifest_digest(manifest: &Value, expected: &str) -> Result<()> {
    if !regex(r"^[a-f0-9]{64}$").is_match(expected) {
        bail!("Pinned candidate manifest digest is required");
    }
    if manifest_digest(manifest)? != expected {
        bail!("Candidate manifest digest mismatch");
    }
    Ok(())
}

/// Stable provenance receipt for an accepted candidate manifest (`candidate_provenance`).
pub fn candidate_provenance(manifest: &Value, public_base: &str) -> Result<Value> {
    let (tag, commit, archive) = manifest_identity(manifest)?;
    let epoch = manifest.get("releaseEpoch").and_then(Value::as_u64);
    let rows = validate_candidates(manifest, &tag, &commit, public_base, epoch, &archive)?;
    let mut packages = Vec::new();
    for (target, row) in &rows {
        let artifact = row
            .get("artifact")
            .and_then(Value::as_object)
            .context("Invalid candidate package row")?;
        packages.push(json!({
            "target": target,
            "identity": row.get("identity"),
            "version": row.get("version"),
            "sha256": artifact.get("sha256"),
            "url": artifact.get("url"),
        }));
    }
    let files = manifest
        .get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|file| {
                    Some(json!({
                        "path": file.get("path")?,
                        "size": file.get("size")?,
                        "sha256": file.get("sha256")?,
                    }))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(json!({
        "schema": 1,
        "tag": tag,
        "commit": commit,
        "archive": archive,
        "releaseEpoch": epoch,
        "manifestSha256": manifest_digest(manifest)?,
        "packages": packages,
        "files": files,
    }))
}

/// Assemble a schema-2 candidate manifest from local handoff receipts and `metadata-*.json` rows.
///
/// Local artifact bytes are not required for packages (their digests stay receipt-bound); metadata
/// files are digest-checked when present in the staged tree.
pub fn assemble_candidate_manifest(
    root: &Path,
    tag: &str,
    commit: &str,
    public_base: &str,
    archive: &str,
    release_epoch: u64,
    smoke_results: Value,
) -> Result<Value> {
    require_release_identity(tag, commit)?;
    let base = public_base.trim_end_matches('/');
    validate_public_base(base)?;
    let mut receipts: BTreeMap<String, (u64, String)> = BTreeMap::new();
    let mut receipt_files = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("handoff-") || !name.ends_with(".json") {
            continue;
        }
        let receipt_name = &name["handoff-".len()..name.len() - ".json".len()];
        let text = fs::read_to_string(&path)?;
        let receipt: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        if receipt.get("schema").and_then(Value::as_u64) == Some(2) {
            validate_commit_receipt(&receipt, commit, receipt_name)?;
        } else {
            validate_handoff_receipt(&receipt, archive, commit, receipt_name)?;
        }
        for row in receipt
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let path_text = row["path"].as_str().unwrap_or("").to_owned();
            let size = row["size"].as_u64().unwrap_or(0);
            let sha = row["sha256"].as_str().unwrap_or("").to_owned();
            if let Some((prior_size, prior_sha)) = receipts.get(&path_text)
                && (*prior_size != size || prior_sha != &sha)
            {
                bail!("Candidate handoffs disagree on file receipts");
            }
            receipts.insert(path_text.clone(), (size, sha));
            receipt_files.push(path_text);
        }
    }
    let mut rows: Vec<Value> = Vec::new();
    let mut metadata_names = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with("metadata-") && name.ends_with(".json") {
            metadata_names.push(path);
        }
    }
    metadata_names.sort();
    for path in &metadata_names {
        let text = fs::read_to_string(path)?;
        let parsed: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if let Some((_size, sha)) = receipts.get(name)
            && sha256_file(path)? != *sha
        {
            bail!("Candidate local digest mismatch: {name}");
        }
        rows.push(parsed);
    }
    if rows.is_empty() {
        bail!("Candidate manifest has no packages");
    }
    let bundle_names: Vec<String> = receipts.keys().cloned().collect();
    let universal = select_windows_bundles(&bundle_names)
        .map(|(universal, _per_arch)| Some(universal))
        .unwrap_or(None);
    let mut packages = Map::new();
    let mut package_list = Vec::new();
    for row in rows {
        let object = row.as_object().context("Invalid candidate package row")?;
        if object.get("commit").and_then(Value::as_str) != Some(commit)
            || object.get("tag").and_then(Value::as_str) != Some(tag)
        {
            bail!("Built package provenance does not match the release");
        }
        let platform = object
            .get("platform")
            .and_then(Value::as_str)
            .context("Invalid candidate package row")?;
        let filename = if platform == "windows" {
            universal
                .clone()
                .context("Receipt is missing staged bytes for windows package")?
        } else {
            object
                .get("filename")
                .and_then(Value::as_str)
                .context("Receipt is missing staged bytes for package")?
                .to_owned()
        };
        let (size, sha) = receipts
            .get(&filename)
            .with_context(|| format!("Receipt is missing staged bytes for {filename}"))?;
        let mut package = object.clone();
        package.remove("filename");
        package.insert(
            "artifact".into(),
            json!({
                "url": format!("{base}/releases/tag/{archive}/{filename}"),
                "sha256": sha,
                "size": size,
            }),
        );
        let arch = package.get("arch").and_then(Value::as_str).unwrap_or("");
        packages.insert(format!("{platform}/{arch}"), Value::Object(package.clone()));
        package_list.push(Value::Object(package));
    }
    let mut file_names: BTreeSet<String> = receipts.keys().cloned().collect();
    file_names.retain(|name| !is_candidate_metadata(name));
    let files: Vec<Value> = file_names
        .into_iter()
        .map(|name| {
            let (size, sha) = &receipts[&name];
            json!({
                "path": name,
                "url": format!("{base}/releases/tag/{archive}/{name}"),
                "size": size,
                "sha256": sha,
            })
        })
        .collect();
    let manifest = json!({
        "schema": 2,
        "tag": tag,
        "commit": commit,
        "releaseEpoch": release_epoch,
        "archive": archive,
        "packages": package_list,
        "files": files,
        "smoke_results": smoke_results,
    });
    validate_candidates(&manifest, tag, commit, base, Some(release_epoch), archive)?;
    Ok(manifest)
}

/// Generate a `SHA256SUMS` body for the local files referenced by a candidate manifest.
pub fn sha256sums_for_candidate(root: &Path, manifest: &Value) -> Result<String> {
    let files = manifest
        .get("files")
        .and_then(Value::as_array)
        .filter(|files| !files.is_empty())
        .context("Candidate manifest has no files")?;
    let mut lines = Vec::new();
    let mut seen = BTreeSet::new();
    for row in files {
        let path_text = row
            .get("path")
            .and_then(Value::as_str)
            .context("Candidate file row is missing path")?;
        relative_artifact_path(path_text)?;
        if !seen.insert(path_text.to_owned()) {
            bail!("Duplicate candidate file receipt: {path_text}");
        }
        let expected_sha = row
            .get("sha256")
            .and_then(Value::as_str)
            .context("Candidate file row is missing sha256")?;
        let expected_size = row
            .get("size")
            .and_then(Value::as_u64)
            .context("Candidate file row is missing size")?;
        let path = root.join(path_text);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("missing candidate file: {path_text}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!("Candidate file is not a regular file: {path_text}");
        }
        if metadata.len() != expected_size {
            bail!("Candidate local size mismatch: {path_text}");
        }
        let actual = sha256_file(&path)?;
        if actual != expected_sha {
            bail!("Candidate local digest mismatch: {path_text}");
        }
        lines.push((path_text.to_owned(), actual));
    }
    lines.sort_by_key(|line| line.0.clone());
    Ok(lines
        .into_iter()
        .map(|(path, sha)| format!("{sha}  {path}\n"))
        .collect())
}

/// Verify a `SHA256SUMS` body against `root`, returning the verified file count.
pub fn verify_sha256sums(root: &Path, sums: &str) -> Result<usize> {
    let mut seen = BTreeSet::new();
    let mut count = 0usize;
    for (line_number, raw) in sums.lines().enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Some((sha, path_text)) = line.split_once("  ") else {
            bail!("Malformed checksum line {}", line_number + 1);
        };
        let sha = sha.trim();
        let path_text = path_text.trim_start_matches('*');
        if !regex(r"^[a-f0-9]{64}$").is_match(sha) {
            bail!("Malformed checksum digest on line {}", line_number + 1);
        }
        relative_artifact_path(path_text)?;
        if !seen.insert(path_text.to_owned()) {
            bail!("Duplicate checksum entry: {path_text}");
        }
        let path = root.join(path_text);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("missing checksum file: {path_text}"))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!("Checksum entry is not a regular file: {path_text}");
        }
        if sha256_file(&path)? != sha {
            bail!("Checksum mismatch: {path_text}");
        }
        count += 1;
    }
    Ok(count)
}

/// Write `SHA256SUMS` for a candidate manifest into `output` after verifying local bytes.
pub fn write_sha256sums(root: &Path, manifest: &Value, output: &Path) -> Result<String> {
    let sums = sha256sums_for_candidate(root, manifest)?;
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(output, &sums)?;
    Ok(sums)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit() -> &'static str {
        "abcdef1234567890abcdef1234567890abcdef12"
    }

    fn package(
        platform: &str,
        arch: &str,
        tag: &str,
        archive: &str,
        filename: &str,
        version: &str,
        extra: Value,
    ) -> Value {
        let mut object = json!({
            "platform": platform,
            "arch": arch,
            "tag": tag,
            "commit": commit(),
            "identity": "Hermes",
            "version": version,
            "artifact": {
                "url": format!("https://example.com/releases/tag/{archive}/{filename}"),
                "sha256": "a".repeat(64),
            }
        });
        if let (Some(target), Some(extra)) = (object.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                target.insert(key.clone(), value.clone());
            }
        }
        object
    }

    fn candidate(tag: &str, archive: &str, epoch: u64) -> Value {
        let version = release_windows_version(tag, Some(epoch)).unwrap();
        let mac = release_version(tag).unwrap();
        json!({
            "schema": 2,
            "tag": tag,
            "commit": commit(),
            "archive": archive,
            "releaseEpoch": epoch,
            "packages": [
                package("macos", "arm64", tag, archive, "Hermes.zip", &mac, json!({"teamId": "ABCDE12345"})),
                package("windows", "x64", tag, archive, "Hermes.msixbundle", &version, json!({
                    "executableVersion": version, "publisher": "CN=Hermes", "applicationId": "HermesApp"
                })),
                package("windows", "arm64", tag, archive, "Hermes.msixbundle", &version, json!({
                    "executableVersion": version, "publisher": "CN=Hermes", "applicationId": "HermesApp"
                })),
            ],
            "files": [{"path": "Hermes.zip", "url": format!("https://example.com/releases/tag/{archive}/Hermes.zip"), "size": 4, "sha256": "a".repeat(64)}],
            "smoke_results": {
                "smoke-darwin-arm64": {"result": "success"},
                "smoke-win32-arm64": {"result": "success"},
                "smoke-win32-x64": {"result": "success"}
            }
        })
    }

    #[test]
    fn tag_deb_and_windows_version_derivations() {
        assert_eq!(deb_version_for_tag("v1.2.3").unwrap(), "1.2.3-1");
        assert_eq!(
            deb_version_for_tag("canary.20260831T120000Z-v1.2.3").unwrap(),
            "1.2.3~canary.20260831T120000Z-1"
        );
        assert_eq!(
            deb_version_for_tag("commit.20260831T120000Z-v1.2.3").unwrap(),
            "1.2.3~commit.20260831T120000Z-1"
        );
        assert_eq!(release_version_for_tag("v1.2.3").unwrap(), "1.2.3");
        assert_eq!(
            release_version_for_tag("canary.20260831T120000Z-v1.2.3").unwrap(),
            "1.2.3+canary.20260831T120000Z"
        );
        assert_eq!(channel_for_tag("v1.2.3").unwrap(), "stable");
        assert_eq!(
            channel_for_tag("canary.20260831T120000Z-v1.2.3").unwrap(),
            "canary"
        );
        assert_eq!(
            channel_for_tag("commit.20260831T120000Z-v1.2.3").unwrap(),
            "commit"
        );
        assert!(deb_version_for_tag("v2026.7.20").is_err());
        assert_eq!(windows_version("1.2.3.4").unwrap(), [1, 2, 3, 4]);
        assert!(windows_version("1.2.3").is_err());
        assert!(windows_version("70000.1.1.1").is_err());
        assert_eq!(
            stamped_windows_version("canary.20260831T120000Z-v1.2.3").unwrap(),
            "26.831.12.0"
        );
        assert_eq!(
            stamped_windows_version("commit.20260831T120000Z-v1.2.3").unwrap(),
            "26.831.12.0"
        );
        assert_eq!(stable_windows_version(0).unwrap(), "1970.0.0.0");
        assert_eq!(
            release_windows_version("canary.20260831T120000Z-v1.2.3", Some(0)).unwrap(),
            "26.831.12.0"
        );
        assert!(release_windows_version("v1.2.3", None).is_err());
        assert!(stamped_epoch("commit.20260231T120000Z-v1.2.3").is_err());
    }

    #[test]
    fn strict_candidate_validation_checks_rows_urls_smokes_and_epoch() {
        let tag = "v0.19.0";
        let manifest = candidate(tag, tag, 1_700_000_000);
        let rows = validate_candidates(
            &manifest,
            tag,
            commit(),
            "https://example.com",
            Some(1_700_000_000),
            tag,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert!(
            validate_candidates(
                &manifest,
                tag,
                commit(),
                "https://example.com",
                Some(1),
                tag
            )
            .is_err()
        );
        assert!(
            validate_candidates(
                &manifest,
                tag,
                commit(),
                "http://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut bad = manifest.clone();
        bad["packages"][0]["artifact"]["url"] =
            json!("https://example.com/releases/tag/other/Hermes.zip");
        assert!(
            validate_candidates(
                &bad,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut bad = manifest.clone();
        bad["packages"][0]["artifact"]["url"] =
            json!("https://example.com/releases/tag/v0.19.0/../evil.zip");
        assert!(
            validate_candidates(
                &bad,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut bad = manifest.clone();
        bad["packages"][0]["teamId"] = json!("bad");
        assert!(
            validate_candidates(
                &bad,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut bad = manifest.clone();
        bad["smoke_results"]["smoke-darwin-arm64"] = json!({"result": "failure"});
        assert!(
            validate_candidates(
                &bad,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut skipped = manifest.clone();
        skipped["smoke_results"] = json!({
            "smoke-darwin-arm64": {"result": "skipped"},
            "smoke-win32-arm64": {"result": "skipped"},
            "smoke-win32-x64": {"result": "skipped"}
        });
        // All-skipped smoke results are accepted by the shared row validator; claim lanes
        // enforce that a release which builds targets actually ran them.
        assert!(
            validate_candidates(
                &skipped,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_ok()
        );
        let mut mixed = manifest.clone();
        mixed["smoke_results"]["smoke-win32-x64"] = json!({"result": "skipped"});
        assert!(
            validate_candidates(
                &mixed,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        let mut stamp = manifest.clone();
        stamp["packages"] = json!([manifest["packages"][0].clone()]);
        stamp["smoke_results"] = json!({
            "smoke-darwin-arm64": {"result": "success"},
            "smoke-win32-arm64": {"result": "skipped"},
            "smoke-win32-x64": {"result": "skipped"}
        });
        assert!(
            validate_candidates(
                &stamp,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_ok()
        );
        // receipt validation requires exactly its group's rows
        let mut mac_only = manifest.clone();
        mac_only["packages"] = json!([manifest["packages"][0].clone()]);
        assert!(
            validate_receipt(
                &mac_only,
                "darwin-arm64",
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_ok()
        );
        let mut windows_only = manifest.clone();
        windows_only["packages"] = json!([
            manifest["packages"][1].clone(),
            manifest["packages"][2].clone()
        ]);
        assert!(
            validate_receipt(
                &windows_only,
                "win32-bundle",
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_ok()
        );
        assert!(
            validate_receipt(
                &manifest,
                "darwin-arm64",
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        assert!(
            validate_receipt(
                &manifest,
                "win32-bundle",
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        assert!(
            validate_receipt(
                &manifest,
                "unknown",
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
        // commit claims accept legacy version rules; stable does not.
        let mut legacy = manifest.clone();
        legacy["packages"][1]["legacyCommitBuild"] = json!(true);
        assert!(
            validate_candidates(
                &legacy,
                tag,
                commit(),
                "https://example.com",
                Some(1_700_000_000),
                tag
            )
            .is_err()
        );
    }

    #[test]
    fn transition_plan_preserves_identity_and_increasing_versions() {
        let old = candidate("v0.19.0", "v0.19.0", 1_700_000_000);
        let mut new = candidate("v0.20.0", "v0.20.0", 1_700_100_000);
        new["commit"] = json!("1234567890abcdef1234567890abcdef12345678");
        for package in new["packages"].as_array_mut().unwrap() {
            package["commit"] = json!("1234567890abcdef1234567890abcdef12345678");
            package["artifact"]["sha256"] = json!("b".repeat(64));
        }
        for file in new["files"].as_array_mut().unwrap() {
            file["sha256"] = json!("b".repeat(64));
        }
        let transitions = plan_transitions(&old, &new, "https://example.com").unwrap();
        assert_eq!(transitions.len(), 3);
        assert_eq!(transitions[0]["target"], "macos-arm64");
        assert_eq!(transitions[2]["target"], "windows-x64");
        assert!(baseline_covers(&old, "darwin-arm64", "https://example.com").unwrap());
        let mut new_receipt = new.clone();
        new_receipt["packages"] = json!([new["packages"][0].clone()]);
        assert!(
            plan_receipt_transitions(&old, &new_receipt, "darwin-arm64", "https://example.com")
                .unwrap()
                .len()
                == 1
        );
        let mut bad = new.clone();
        bad["packages"][0]["teamId"] = json!("ZZZZZ99999");
        assert!(plan_transitions(&old, &bad, "https://example.com").is_err());
        let mut down = new.clone();
        down["releaseEpoch"] = json!(1_000_000);
        down["packages"][1]["version"] =
            json!(release_windows_version("v0.20.0", Some(1_000_000)).unwrap());
        down["packages"][2]["version"] =
            json!(release_windows_version("v0.20.0", Some(1_000_000)).unwrap());
        down["packages"][1]["executableVersion"] =
            json!(release_windows_version("v0.20.0", Some(1_000_000)).unwrap());
        down["packages"][2]["executableVersion"] =
            json!(release_windows_version("v0.20.0", Some(1_000_000)).unwrap());
        assert!(plan_transitions(&old, &down, "https://example.com").is_err());
    }

    #[test]
    fn bundle_env_validation_and_assignment_parsing() {
        let parsed = validate_bundle_env(&json!({
            "HERMES_HOME": "/tmp/home",
            "HERMES_DATA_DIR_SUFFIX": null
        }))
        .unwrap();
        assert_eq!(parsed["HERMES_HOME"], Some("/tmp/home".to_owned()));
        assert_eq!(parsed["HERMES_DATA_DIR_SUFFIX"], None);
        assert!(validate_bundle_env(&json!({"SECRET": "x"})).is_err());
        assert!(validate_bundle_env(&json!({"HERMES_HOME": 1})).is_err());
        let parsed = parse_bundle_env_assignments(
            &["HERMES_HOME=/x".to_owned()],
            &["HERMES_DATA_DIR_SUFFIX".to_owned()],
        )
        .unwrap();
        assert_eq!(parsed["HERMES_DATA_DIR_SUFFIX"], None);
        assert!(parse_bundle_env_assignments(&["NOPE".to_owned()], &[]).is_err());
        assert!(
            parse_bundle_env_assignments(
                &["HERMES_HOME=/x".to_owned()],
                &["HERMES_HOME".to_owned()]
            )
            .is_err()
        );
    }

    #[test]
    fn handoff_receipts_stage_and_validate_local_files() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(temporary.path().join("Hermes.zip"), b"zip-bytes").unwrap();
        fs::write(temporary.path().join("Hermes.zip.blockmap"), b"map").unwrap();
        let receipt = stage_handoff_receipt(
            temporary.path(),
            "v0.19.0",
            commit(),
            "darwin-arm64",
            &["*.zip*".to_owned()],
        )
        .unwrap();
        assert_eq!(receipt["schema"], 1);
        assert_eq!(receipt["files"].as_array().unwrap().len(), 2);
        assert!(temporary.path().join("handoff-darwin-arm64.json").is_file());
        assert!(validate_handoff_receipt(&receipt, "v0.19.0", commit(), "darwin-arm64").is_ok());
        assert!(validate_handoff_receipt(&receipt, "v0.19.0", commit(), "other").is_err());
        assert!(
            stage_handoff_receipt(
                temporary.path(),
                "v0.19.0",
                commit(),
                "bad_name",
                &["*.zip".to_owned()]
            )
            .is_err()
        );
        assert!(
            stage_handoff_receipt(
                temporary.path(),
                "v0.19.0",
                commit(),
                "missing",
                &["*.nope".to_owned()]
            )
            .is_err()
        );
        let commit_receipt = json!({
            "schema": 2,
            "commit": commit(),
            "name": "termux",
            "files": [{"path": "a.deb", "size": 1, "sha256": "a".repeat(64)}]
        });
        assert!(validate_commit_receipt(&commit_receipt, commit(), "termux").is_ok());
        assert!(validate_commit_receipt(&commit_receipt, commit(), "other").is_err());
        let mut tagged = commit_receipt.clone();
        tagged["tag"] = json!("v1.0.0");
        assert!(validate_commit_receipt(&tagged, commit(), "termux").is_err());
        assert!(relative_artifact_path("Hermes.zip").is_ok());
        assert!(relative_artifact_path("../evil").is_err());
        assert!(relative_artifact_path("CON.txt").is_err());
        assert!(relative_artifact_path("a\\b").is_err());
    }

    #[test]
    fn appinstaller_round_trip_and_bundle_manifest_validation() {
        let temporary = tempfile::tempdir().unwrap();
        let out = temporary.path().join("win32/stable.appinstaller");
        write_appinstaller(
            &out,
            "Hermes",
            "CN=Hermes",
            "1.2.3.4",
            "https://example.com/feed/stable.appinstaller",
            "https://example.com/bundles/Hermes.msixbundle",
            "automatic",
        )
        .unwrap();
        let text = fs::read_to_string(&out).unwrap();
        let parsed = parse_appinstaller(&text).unwrap();
        assert_eq!(parsed["mainBundle"]["name"], "Hermes");
        assert_eq!(parsed["onLaunch"], true);
        assert_eq!(parsed["version"], "1.2.3.4");
        assert!(render_appinstaller("", "p", "1", "u", "a", "automatic").is_err());
        assert!(render_appinstaller("i", "p", "1", "u", "a", "invalid").is_err());
        let pinned = render_appinstaller(
            "Hermes",
            "CN=Hermes",
            "1.2.3.4",
            "https://e/x",
            "https://e/y",
            "pinned",
        )
        .unwrap();
        assert_eq!(parse_appinstaller(&pinned).unwrap()["onLaunch"], false);
        assert!(parse_appinstaller("<Wrong/>").is_err());

        let manifest = br#"<Bundle xmlns="http://schemas.microsoft.com/appx/2010/manifest"><Identity Name="Hermes" Publisher="CN=Hermes" Version="1.2.3.4"/><Packages><Package Type="application" Architecture="x64" FileName="x.msix"/></Packages></Bundle>"#;
        let mut bundle = crate::backup_archive::ArchiveEntry::file(
            "AppxMetadata/AppxBundleManifest.xml",
            manifest.to_vec(),
        );
        bundle.mode = Some(0o644);
        let bytes = crate::backup_archive::encode_zip(&[bundle]).unwrap();
        let row = json!({"platform": "windows", "arch": "x64", "identity": "Hermes", "publisher": "CN=Hermes", "version": "1.2.3.4", "applicationId": "HermesApp"});
        validate_windows_arch_bundle(&bytes, &row).unwrap();
        let mut wrong_arch = row.clone();
        wrong_arch["arch"] = json!("arm64");
        assert!(validate_windows_arch_bundle(&bytes, &wrong_arch).is_err());
        assert!(validate_windows_bundle(&bytes, &[row.clone(), row.clone()]).is_err());

        let universal = br#"<Bundle><Identity Name="Hermes" Publisher="CN=Hermes" Version="1.2.3.4"/><Packages><Package Type="application" Architecture="x64"/><Package Type="application" Architecture="arm64"/></Packages></Bundle>"#;
        let entry = crate::backup_archive::ArchiveEntry::file(
            "AppxMetadata/AppxBundleManifest.xml",
            universal.to_vec(),
        );
        let universal_bytes = crate::backup_archive::encode_zip(&[entry]).unwrap();
        let mut arm = row.clone();
        arm["arch"] = json!("arm64");
        validate_windows_bundle(&universal_bytes, &[row, arm]).unwrap();

        let (universal, per_arch) = select_windows_bundles(&[
            "HermesBundled-1.0-win.msixbundle".to_owned(),
            "HermesBundled-1.0-win-x64.msixbundle".to_owned(),
            "HermesBundled-1.0-win-arm64.msixbundle".to_owned(),
        ])
        .unwrap();
        assert_eq!(universal, "HermesBundled-1.0-win.msixbundle");
        assert_eq!(per_arch["arm64"], "HermesBundled-1.0-win-arm64.msixbundle");
        let (universal, per_arch) =
            select_windows_bundles(&["HermesBundled-1.0-win.msixbundle".to_owned()]).unwrap();
        assert_eq!(universal, "HermesBundled-1.0-win.msixbundle");
        assert!(per_arch.is_empty());
        assert!(
            select_windows_bundles(&["HermesBundled-1.0-win-x64.msixbundle".to_owned()]).is_err()
        );
        assert!(
            select_windows_bundles(&["HermesBundled-1.0-weird.msixbundle".to_owned()]).is_err()
        );
    }

    #[test]
    fn assembly_checksums_digest_and_provenance_are_receipt_bound() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let tag = "v0.19.0";
        let commit_value = commit();
        let epoch = 1_700_000_000u64;
        let version = release_windows_version(tag, Some(epoch)).unwrap();
        let mac = release_version(tag).unwrap();
        // Package metadata rows.
        fs::write(
            root.join("metadata-macos.json"),
            json!({
                "platform": "macos", "arch": "arm64", "tag": tag, "commit": commit_value,
                "identity": "Hermes", "version": mac, "teamId": "ABCDE12345", "filename": "Hermes.zip"
            })
            .to_string(),
        )
        .unwrap();
        for arch in ["x64", "arm64"] {
            fs::write(
                root.join(format!("metadata-win-{arch}.json")),
                json!({
                    "platform": "windows", "arch": arch, "tag": tag, "commit": commit_value,
                    "identity": "Hermes", "version": version, "executableVersion": version,
                    "publisher": "CN=Hermes", "applicationId": "HermesApp"
                })
                .to_string(),
            )
            .unwrap();
        }
        fs::write(root.join("Hermes.zip"), b"zip-bytes").unwrap();
        fs::write(root.join("Hermes-win.msixbundle"), b"msix").unwrap();
        let mac_handoff = stage_handoff_receipt(
            root,
            tag,
            commit_value,
            "darwin-arm64",
            &["Hermes.zip".to_owned()],
        )
        .unwrap();
        assert!(mac_handoff["files"].as_array().unwrap().len() == 1);
        let win_handoff = stage_handoff_receipt(
            root,
            tag,
            commit_value,
            "win32-x64",
            &["Hermes-win.msixbundle".to_owned()],
        )
        .unwrap();
        assert_eq!(win_handoff["schema"], 1);
        let smoke_results = json!({
            "smoke-darwin-arm64": {"result": "success"},
            "smoke-win32-arm64": {"result": "success"},
            "smoke-win32-x64": {"result": "success"}
        });
        let manifest = assemble_candidate_manifest(
            root,
            tag,
            commit_value,
            "https://example.com",
            tag,
            epoch,
            smoke_results,
        );
        let manifest = match manifest {
            Ok(value) => value,
            Err(error) => panic!("assembly failed: {error:#}"),
        };
        assert_eq!(manifest["packages"].as_array().unwrap().len(), 3);
        assert_eq!(manifest["files"].as_array().unwrap().len(), 2);
        validate_candidates(
            &manifest,
            tag,
            commit_value,
            "https://example.com",
            Some(epoch),
            tag,
        )
        .unwrap();
        let with_smokes = manifest.clone();
        validate_candidates(
            &with_smokes,
            tag,
            commit_value,
            "https://example.com",
            Some(epoch),
            tag,
        )
        .unwrap();
        let digest = manifest_digest(&with_smokes).unwrap();
        verify_manifest_digest(&with_smokes, &digest).unwrap();
        assert!(verify_manifest_digest(&with_smokes, &"0".repeat(64)).is_err());
        let provenance = candidate_provenance(&with_smokes, "https://example.com").unwrap();
        assert_eq!(provenance["manifestSha256"], digest);
        assert_eq!(provenance["packages"].as_array().unwrap().len(), 3);
        let sums = sha256sums_for_candidate(root, &with_smokes).unwrap();
        assert!(sums.contains("Hermes.zip"));
        assert!(sums.contains("Hermes-win.msixbundle"));
        assert_eq!(verify_sha256sums(root, &sums).unwrap(), 2);
        fs::write(root.join("Hermes.zip"), b"tampered").unwrap();
        assert!(sha256sums_for_candidate(root, &with_smokes).is_err());
        assert!(verify_sha256sums(root, &sums).is_err());
        let sums_path = root.join("SHA256SUMS");
        fs::write(root.join("Hermes.zip"), b"zip-bytes").unwrap();
        write_sha256sums(root, &with_smokes, &sums_path).unwrap();
        assert!(sums_path.is_file());
        // handoff stage rejects symlink escapes on Unix.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("Hermes.zip"), root.join("link.zip")).unwrap();
            assert!(
                stage_handoff_receipt(root, tag, commit_value, "linux", &["link.zip".to_owned()])
                    .is_err()
            );
        }
    }
}
