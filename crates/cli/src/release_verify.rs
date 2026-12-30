//! Release artifact verification helpers ported from `scripts/bundles/release_artifacts.py`
//! and `scripts/releases/darwin.py`.
//!
//! Covers native package provenance (`stamp_matches`), DMG blockmap sizes, Squirrel.Mac ZIP
//! owner-write/size guards, codesign verification through an injectable [`CommandRunner`], macOS
//! update feed validation, and bounded candidate manifest receipt checks against local files.

use std::fs;
use std::io::Read;
use std::path::{Component, Path};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha512};

use crate::gateway_service::{CommandOutput, CommandRunner};
use crate::release_metadata::{
    is_canary_tag, is_commit_tag, is_valid_version, release_version, tag_core,
};

pub const SQUIRREL_ZIP_LIMIT: u64 = 1 << 30;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static regex")
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::backup_archive::sha256_hex(bytes)
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn sha512_base64(bytes: &[u8]) -> String {
    base64_encode(&Sha512::digest(bytes))
}

/// Verify a built package's install stamp matches the release tag/commit and channel request.
pub fn stamp_matches(
    stamp: &Value,
    tag: &str,
    commit: &str,
    channel_request: Option<&Value>,
    legacy_commit_build: bool,
) -> Result<()> {
    let get = |key: &str| stamp.get(key).cloned().unwrap_or(Value::Null);
    if let Some(request) = channel_request {
        if request.get("receiverCandidate").and_then(Value::as_bool) == Some(true) {
            let ok = stamp.get("channelBuild").is_none_or(Value::is_null)
                && get("source") == "build"
                && stamp.get("receiverProtocol").and_then(Value::as_u64) == Some(1)
                && get("displayVersion") == request.get("version").cloned().unwrap_or(Value::Null)
                && get("commit") == commit
                && get("tag") == request.get("releaseTag").cloned().unwrap_or(Value::Null)
                && get("baseVersion")
                    == request.get("sourceVersion").cloned().unwrap_or(Value::Null);
            if !ok {
                bail!("Receiver candidate must use ordinary stable update ownership");
            }
            return Ok(());
        }
        let ok = get("source") == "channel-build"
            && stamp.get("channelBuild") == Some(request)
            && get("commit") == commit
            && stamp.get("tag").is_none_or(Value::is_null);
        if !ok {
            bail!("Built package provenance does not match the channel request");
        }
        return Ok(());
    }
    if legacy_commit_build {
        if !is_commit_tag(tag) {
            bail!("Legacy commit build mode is only allowed for commit claims");
        }
        let ok = get("source") == "commit-build"
            && get("commit") == commit
            && stamp.get("tag").is_none_or(Value::is_null)
            && get("baseVersion").as_str() == tag_core(tag).as_deref();
        if !ok {
            bail!("Built legacy commit package provenance does not match the claim");
        }
        return Ok(());
    }
    let expected_version =
        release_version(tag).with_context(|| format!("Not a release tag: {tag:?}"))?;
    if get("commit") != commit || get("tag") != tag || get("baseVersion") != expected_version {
        bail!("Built package provenance does not match the release");
    }
    if (get("source") == "commit-build") != is_commit_tag(tag) {
        bail!("Built package update ownership does not match the release kind");
    }
    Ok(())
}

/// Verify `.blockmap` is gzip-JSON whose single file's chunk sizes sum to the artifact size.
pub fn verify_blockmap_size(artifact: &Path) -> Result<usize> {
    let blockmap = artifact.with_file_name(format!(
        "{}.blockmap",
        artifact
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("artifact")
    ));
    if !blockmap.is_file() {
        bail!("Missing DMG blockmap: {}", blockmap.display());
    }
    let compressed =
        fs::read(&blockmap).with_context(|| format!("read blockmap {}", blockmap.display()))?;
    let mut decoder = GzDecoder::new(compressed.as_slice());
    let mut json = String::new();
    decoder.read_to_string(&mut json).map_err(|error| {
        anyhow::anyhow!("Invalid DMG blockmap: {} ({error})", blockmap.display())
    })?;
    let data: Value = serde_json::from_str(&json).map_err(|error| {
        anyhow::anyhow!("Invalid DMG blockmap: {} ({error})", blockmap.display())
    })?;
    let files = data.get("files").and_then(Value::as_array);
    if files.is_none_or(|files| files.len() != 1 || !files[0].is_object()) {
        bail!("Invalid DMG blockmap structure: {}", blockmap.display());
    }
    let sizes = files
        .and_then(|files| files[0].get("sizes"))
        .and_then(Value::as_array);
    let Some(sizes) = sizes else {
        bail!("Invalid DMG blockmap chunk sizes: {}", blockmap.display());
    };
    let mut total: u64 = 0;
    for size in sizes {
        let Some(size) = size.as_u64() else {
            bail!("Invalid DMG blockmap chunk sizes: {}", blockmap.display());
        };
        total = total
            .checked_add(size)
            .context("DMG blockmap size overflow")?;
    }
    let actual = fs::metadata(artifact)
        .with_context(|| format!("stat artifact {}", artifact.display()))?
        .len();
    if total != actual {
        bail!(
            "DMG blockmap covers {total} bytes, but {} is {actual} bytes",
            artifact
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("artifact")
        );
    }
    Ok(sizes.len())
}

/// Squirrel.Mac before Electron 44.7 crashes downloading updates >= 1 GiB.
pub fn require_squirrel_downloadable(package: &Path) -> Result<u64> {
    let size = fs::metadata(package)
        .with_context(|| format!("stat update ZIP {}", package.display()))?
        .len();
    if size >= SQUIRREL_ZIP_LIMIT {
        bail!(
            "update ZIP is {size} bytes; Squirrel.Mac before Electron 44.7 crashes downloading 1 GiB or more"
        );
    }
    Ok(size)
}

/// Every non-symlink ZIP entry carrying Unix mode bits must be owner-writable so ShipIt can clear
/// quarantine. Returns the number of checked entries.
pub fn require_owner_write(zip_bytes: &[u8]) -> Result<usize> {
    let entries =
        crate::backup_archive::decode_zip_entries(zip_bytes).context("decode update ZIP")?;
    let mut locked = Vec::new();
    let mut checked = 0usize;
    for (name, member) in entries {
        let Some(mode) = member.mode else {
            continue;
        };
        if member.symlink {
            continue;
        }
        checked += 1;
        if mode & 0o200 == 0 {
            locked.push(name);
        }
    }
    if !locked.is_empty() {
        let preview: Vec<&str> = locked.iter().take(3).map(String::as_str).collect();
        bail!(
            "{} update ZIP entries lack owner write; ShipIt cannot install it ({preview:?})",
            locked.len()
        );
    }
    Ok(checked)
}

fn command_failed(label: &str, output: &CommandOutput) -> String {
    let detail = if output.stderr.trim().is_empty() {
        output.stdout.trim().to_owned()
    } else {
        output.stderr.trim().to_owned()
    };
    format!(
        "{label} failed (exit {}): {detail}",
        output
            .code
            .map_or_else(|| "unknown".to_owned(), |code| code.to_string())
    )
}

/// Verify a macOS signature with `codesign` through the injected runner and return the Team ID.
/// `strict` selects `--verify --strict` (app) instead of `--verify --verbose=2` (DMG).
pub fn verify_codesign(
    runner: &dyn CommandRunner,
    path: &Path,
    expected_team: Option<&str>,
    strict: bool,
) -> Result<String> {
    let path_arg = path.display().to_string();
    let verify_args: Vec<String> = if strict {
        ["--verify", "--strict", &path_arg]
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        ["--verify", "--verbose=2", &path_arg]
            .into_iter()
            .map(str::to_owned)
            .collect()
    };
    let verify = runner
        .run("codesign", &verify_args)
        .map_err(anyhow::Error::msg)?;
    if !verify.success {
        bail!("{}", command_failed("codesign --verify", &verify));
    }
    let info = runner
        .run(
            "codesign",
            &["-dv".to_owned(), "--verbose=4".to_owned(), path_arg.clone()],
        )
        .map_err(anyhow::Error::msg)?;
    if !info.success {
        bail!("{}", command_failed("codesign -dv", &info));
    }
    let team_re = regex(r"(?m)^TeamIdentifier=([A-Z0-9]{10})$");
    let team = team_re
        .captures(&info.stderr)
        .map(|captures| captures[1].to_owned());
    match (team, expected_team) {
        (Some(team), Some(expected)) if team != expected => {
            bail!("Signed DMG team differs from signed app");
        }
        (None, None) => bail!("Signed app has no Developer ID team"),
        (None, Some(_)) => bail!("Signed DMG team differs from signed app"),
        (Some(team), _) => Ok(team),
    }
}

/// Parsed macOS update feed.
#[derive(Clone, Debug, PartialEq)]
pub struct MacFeed {
    pub version: String,
    pub files: Vec<Value>,
    pub path: Option<String>,
    pub sha512: Option<String>,
}

pub fn parse_mac_feed(text: &str) -> Result<MacFeed> {
    let value = hermes_config::document::parse_document(text.trim_start_matches('\u{feff}'))
        .map_err(|_| anyhow::anyhow!("Invalid macOS update feed"))?;
    let Some(object) = value.as_object() else {
        bail!("Invalid macOS update feed");
    };
    let version = object
        .get("version")
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    if !is_valid_version(&version) {
        bail!("Invalid macOS update feed");
    }
    let Some(files) = object.get("files").and_then(Value::as_array) else {
        bail!("Invalid macOS update feed");
    };
    if files.is_empty() {
        bail!("Invalid macOS update feed");
    }
    let hash_re = regex(r"^[A-Za-z0-9+/]{86}==$");
    for entry in files {
        let Some(entry) = entry.as_object() else {
            bail!("Invalid macOS artifact metadata");
        };
        let url = entry.get("url").and_then(Value::as_str);
        let sha512 = entry.get("sha512").and_then(Value::as_str);
        let size = entry.get("size");
        let valid_size = size.and_then(Value::as_u64).is_some_and(|size| size > 0)
            && size.and_then(Value::as_i64).is_some();
        if url.is_none() || sha512.is_none_or(|hash| !hash_re.is_match(hash)) || !valid_size {
            bail!("Invalid macOS artifact metadata");
        }
    }
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    let sha512 = object
        .get("sha512")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(path) = &path
        && !files.iter().any(|entry| {
            entry.get("url").and_then(Value::as_str) == Some(path.as_str())
                && entry.get("sha512").and_then(Value::as_str) == sha512.as_deref()
        })
    {
        bail!("Legacy feed path/hash disagrees with files");
    }
    Ok(MacFeed {
        version,
        files: files.clone(),
        path,
        sha512,
    })
}

pub fn mac_feed_references(text: &str) -> Result<Vec<String>> {
    let feed = parse_mac_feed(text)?;
    let url_re = regex(
        r"^/releases/tag/(?:v|rc\.[1-9]\d*-v|canary\.20\d{6}T\d{6}Z-v)[0-9A-Za-z.+-]+/[0-9A-Za-z._+-]+\.(zip|dmg)$",
    );
    let mut references = Vec::new();
    for entry in &feed.files {
        let url = entry
            .get("url")
            .and_then(Value::as_str)
            .context("feed entry missing url")?;
        if !url_re.is_match(url) {
            bail!("Invalid macOS artifact path: {url}");
        }
        let key = &url[1..];
        references.push(key.to_owned());
        references.push(format!("{key}.blockmap"));
    }
    Ok(references)
}

/// Verify a feed lists exactly one entry for `artifact` with matching size and SHA-512.
pub fn verify_feed_entry(feed_name: &str, feed_text: &str, artifact: &Path) -> Result<()> {
    let feed = parse_mac_feed(feed_text)?;
    let name = artifact
        .file_name()
        .and_then(|name| name.to_str())
        .context("artifact has no UTF-8 filename")?;
    let matches: Vec<&Value> = feed
        .files
        .iter()
        .filter(|entry| entry.get("url").and_then(Value::as_str) == Some(name))
        .collect();
    if matches.len() != 1 {
        bail!(
            "macOS feed {feed_name} must list exactly one entry for {name}, found {}",
            matches.len()
        );
    }
    let bytes = fs::read(artifact).with_context(|| format!("read {}", artifact.display()))?;
    let size = matches[0].get("size").and_then(Value::as_u64);
    let sha512 = matches[0].get("sha512").and_then(Value::as_str);
    if size != Some(bytes.len() as u64) || sha512 != Some(sha512_base64(&bytes).as_str()) {
        bail!("macOS feed {feed_name} disagrees with {name} on disk");
    }
    Ok(())
}

/// Validate a candidate manifest's structure and local file receipts
/// (`scripts/releases/stable.py::validate_candidates` bounded).
pub fn verify_candidate_manifest(
    root: &Path,
    manifest_path: &Path,
    public_base: &str,
) -> Result<Value> {
    let raw = fs::read_to_string(manifest_path)
        .with_context(|| format!("read candidate manifest {}", manifest_path.display()))?;
    let manifest: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
        .context("candidate manifest is not valid JSON")?;
    let object = manifest
        .as_object()
        .context("candidate manifest top level is not an object")?;
    let tag = object
        .get("tag")
        .and_then(Value::as_str)
        .context("candidate manifest is missing tag")?;
    let commit = object
        .get("commit")
        .and_then(Value::as_str)
        .context("candidate manifest is missing commit")?;
    if !regex(r"^[a-f0-9]{40}$").is_match(commit) {
        bail!("Candidate manifest has an invalid commit");
    }
    let archive = object
        .get("archive")
        .and_then(Value::as_str)
        .filter(|archive| !archive.is_empty() && !archive.contains(".."))
        .context("Candidate manifest has an invalid archive")?;
    let base = public_base.trim_end_matches('/');
    if !base.starts_with("https://") && !base.starts_with("http://127.0.0.1") {
        bail!("Invalid candidate public base");
    }
    let files = object
        .get("files")
        .and_then(Value::as_array)
        .context("Candidate manifest is missing files")?;
    if files.is_empty() {
        bail!("Candidate manifest has no files");
    }
    let sha_re = regex(r"^[a-f0-9]{64}$");
    let mut paths = std::collections::BTreeSet::new();
    let mut by_url = std::collections::BTreeMap::new();
    for file in files {
        let Some(file) = file.as_object() else {
            bail!("Invalid candidate file row");
        };
        let path = file
            .get("path")
            .and_then(Value::as_str)
            .context("Candidate file row is missing path")?;
        let relative = Path::new(path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
            || path.contains('\\')
            || path.contains(':')
            || path.contains('?')
            || path.contains('#')
            || path.starts_with('/')
            || path.contains("//")
        {
            bail!("Invalid artifact path");
        }
        if !paths.insert(path.to_owned()) {
            bail!("Duplicate candidate file receipt: {path}");
        }
        let url = file
            .get("url")
            .and_then(Value::as_str)
            .context("Candidate file row is missing url")?;
        let expected_url = format!("{base}/releases/tag/{archive}/{path}");
        let sha256 = file
            .get("sha256")
            .and_then(Value::as_str)
            .context("Candidate file row is missing sha256")?;
        let size = file.get("size").and_then(Value::as_u64);
        if url != expected_url || !sha_re.is_match(sha256) || size.is_none() {
            bail!("Invalid artifact URL or digest");
        }
        by_url.insert(url.to_owned(), sha256.to_owned());
        let on_disk = root.join(path);
        if on_disk.is_file() {
            let bytes = fs::read(&on_disk)
                .with_context(|| format!("read candidate file {}", on_disk.display()))?;
            if Some(bytes.len() as u64) != size {
                bail!("Candidate local size mismatch: {path}");
            }
            if !sha256_hex(&bytes).eq_ignore_ascii_case(sha256) {
                bail!("Candidate local digest mismatch: {path}");
            }
        }
    }
    let packages = object
        .get("packages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut targets = std::collections::BTreeSet::new();
    for package in &packages {
        let Some(package) = package.as_object() else {
            bail!("Invalid candidate package row");
        };
        if package.get("commit").and_then(Value::as_str) != Some(commit)
            || package.get("tag").and_then(Value::as_str) != Some(tag)
        {
            bail!("Built package provenance does not match the release");
        }
        let target = (
            package
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or(""),
            package.get("arch").and_then(Value::as_str).unwrap_or(""),
        );
        if target.0.is_empty() || target.1.is_empty() || !targets.insert(target) {
            bail!("Candidate package rows have duplicate or missing target");
        }
        let artifact = package
            .get("artifact")
            .and_then(Value::as_object)
            .context("Candidate package row is missing artifact")?;
        let url = artifact.get("url").and_then(Value::as_str).unwrap_or("");
        let sha256 = artifact.get("sha256").and_then(Value::as_str).unwrap_or("");
        if by_url.get(url).map(String::as_str) != Some(sha256) {
            bail!("Package receipts differ from candidate file receipts");
        }
    }
    if packages.is_empty() && files.is_empty() {
        bail!("Candidate manifest has no packages");
    }
    Ok(manifest)
}

/// Convenience wrapper: reject `--tag` shapes that are not release/canary identities.
pub fn release_channel_for_tag(tag: &str) -> Result<&'static str> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeRunner {
        calls: Mutex<Vec<(String, Vec<String>)>>,
        responses: Mutex<Vec<(String, &'static str, CommandOutput)>>,
    }

    impl FakeRunner {
        fn respond(&self, program: &str, marker: &'static str, output: CommandOutput) {
            self.responses
                .lock()
                .unwrap()
                .push((program.to_owned(), marker, output));
        }
        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(
            &self,
            program: &str,
            args: &[String],
        ) -> std::result::Result<CommandOutput, String> {
            self.calls
                .lock()
                .unwrap()
                .push((program.to_owned(), args.to_vec()));
            let mut responses = self.responses.lock().unwrap();
            if let Some(index) = responses.iter().position(|(name, marker, _)| {
                name == program && args.iter().any(|arg| arg == marker)
            }) {
                return Ok(responses.remove(index).2);
            }
            Ok(CommandOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    fn write_blockmap(artifact: &Path, sizes: &[u64]) {
        let json = serde_json::json!({"files": [{"sizes": sizes}]}).to_string();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(json.as_bytes()).unwrap();
        let bytes = encoder.finish().unwrap();
        fs::write(
            artifact.with_file_name(format!(
                "{}.blockmap",
                artifact.file_name().unwrap().to_str().unwrap()
            )),
            bytes,
        )
        .unwrap();
    }

    #[test]
    fn blockmap_size_and_squirrel_download_limit() {
        let dir = tempfile::tempdir().unwrap();
        let artifact = dir.path().join("Hermes.dmg");
        fs::write(&artifact, b"1234567890").unwrap();
        write_blockmap(&artifact, &[4, 6]);
        assert_eq!(verify_blockmap_size(&artifact).unwrap(), 2);
        write_blockmap(&artifact, &[4, 5]);
        assert!(
            verify_blockmap_size(&artifact)
                .unwrap_err()
                .to_string()
                .contains("covers 9 bytes")
        );
        let zip = dir.path().join("Hermes.zip");
        fs::write(&zip, b"small").unwrap();
        assert_eq!(require_squirrel_downloadable(&zip).unwrap(), 5);
    }

    #[test]
    fn owner_write_check_rejects_read_only_and_skips_symlinks() {
        let mut read_only =
            crate::backup_archive::ArchiveEntry::file("app/file.txt", b"x".to_vec());
        read_only = read_only.with_mode(Some(0o444));
        let bytes = crate::backup_archive::encode_zip(&[read_only]).unwrap();
        assert!(
            require_owner_write(&bytes)
                .unwrap_err()
                .to_string()
                .contains("lack owner write")
        );
        let mut writable = crate::backup_archive::ArchiveEntry::file("app/file.txt", b"x".to_vec());
        writable = writable.with_mode(Some(0o644));
        let mut link = crate::backup_archive::ArchiveEntry::file("app/link", b"file.txt".to_vec());
        link.mode = Some(0o777);
        link.symlink = true;
        let bytes = crate::backup_archive::encode_zip(&[writable, link]).unwrap();
        assert_eq!(require_owner_write(&bytes).unwrap(), 1);
    }

    #[test]
    fn stamp_matches_normal_canary_commit_and_channel_shapes() {
        let commit = "abcdef1234567890abcdef1234567890abcdef12";
        let normal = serde_json::json!({
            "commit": commit,
            "tag": "v0.19.0",
            "baseVersion": "0.19.0",
            "source": "ci"
        });
        assert!(stamp_matches(&normal, "v0.19.0", commit, None, false).is_ok());
        let wrong = serde_json::json!({
            "commit": commit,
            "tag": "v0.19.0",
            "baseVersion": "0.18.0",
            "source": "ci"
        });
        assert!(stamp_matches(&wrong, "v0.19.0", commit, None, false).is_err());

        let canary = serde_json::json!({
            "commit": commit,
            "tag": "canary.20260101T120000Z-v0.19.0",
            "baseVersion": "0.19.0+canary.20260101T120000Z",
            "source": "ci"
        });
        assert!(
            stamp_matches(
                &canary,
                "canary.20260101T120000Z-v0.19.0",
                commit,
                None,
                false
            )
            .is_ok()
        );

        let commit_build = serde_json::json!({
            "commit": commit,
            "tag": "commit.20260101T120000Z-v0.19.0",
            "baseVersion": "0.19.0+commit.20260101T120000Z",
            "source": "commit-build"
        });
        assert!(
            stamp_matches(
                &commit_build,
                "commit.20260101T120000Z-v0.19.0",
                commit,
                None,
                false
            )
            .is_ok()
        );
        assert!(
            stamp_matches(
                &normal,
                "commit.20260101T120000Z-v0.19.0",
                commit,
                None,
                false
            )
            .is_err()
        );

        let request = serde_json::json!({
            "schema": 1,
            "channel": "preview",
            "commit": commit,
            "version": "0.0.1",
            "sourceVersion": "0.19.0",
            "releaseTag": "v0.19.0"
        });
        let channel_stamp = serde_json::json!({
            "source": "channel-build",
            "channelBuild": request,
            "commit": commit,
            "tag": null
        });
        assert!(stamp_matches(&channel_stamp, "v0.19.0", commit, Some(&request), false).is_ok());
    }

    #[test]
    fn codesign_parses_team_identifier_and_mismatch() {
        let runner = FakeRunner::default();
        runner.respond(
            "codesign",
            "-dv",
            CommandOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: "Identifier=ai.hermes.app\nTeamIdentifier=ABCDE12345\n".to_owned(),
            },
        );
        let team = verify_codesign(
            &runner,
            Path::new("/tmp/Hermes.app"),
            Some("ABCDE12345"),
            true,
        )
        .unwrap();
        assert_eq!(team, "ABCDE12345");
        let calls = runner.calls();
        assert_eq!(calls[0].1, vec!["--verify", "--strict", "/tmp/Hermes.app"]);

        let runner = FakeRunner::default();
        runner.respond(
            "codesign",
            "-dv",
            CommandOutput {
                code: Some(0),
                success: true,
                stdout: String::new(),
                stderr: "TeamIdentifier=ZZZZZ99999\n".to_owned(),
            },
        );
        assert!(
            verify_codesign(
                &runner,
                Path::new("/tmp/Hermes.dmg"),
                Some("ABCDE12345"),
                false
            )
            .is_err()
        );

        let runner = FakeRunner::default();
        runner.respond(
            "codesign",
            "--verify",
            CommandOutput {
                code: Some(1),
                success: false,
                stdout: String::new(),
                stderr: "code object is not signed at all".to_owned(),
            },
        );
        assert!(verify_codesign(&runner, Path::new("/tmp/x"), None, true).is_err());
    }

    #[test]
    fn mac_feed_validation_and_disk_digest_check() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("HermesBundled-0.19.0-mac-arm64.zip");
        let bytes = b"zip-bytes";
        fs::write(&zip, bytes).unwrap();
        let hash = sha512_base64(bytes);
        let feed = format!(
            "version: 0.19.0\nfiles:\n  - url: HermesBundled-0.19.0-mac-arm64.zip\n    sha512: {hash}\n    size: {}\n",
            bytes.len()
        );
        verify_feed_entry("stable-mac.yml", &feed, &zip).unwrap();
        let references = mac_feed_references(&format!(
            "version: 0.19.0\nfiles:\n  - url: /releases/tag/v0.19.0/HermesBundled-0.19.0-mac-arm64.zip\n    sha512: {hash}\n    size: {}\n",
            bytes.len()
        ))
        .unwrap();
        assert_eq!(
            references,
            vec![
                "releases/tag/v0.19.0/HermesBundled-0.19.0-mac-arm64.zip".to_owned(),
                "releases/tag/v0.19.0/HermesBundled-0.19.0-mac-arm64.zip.blockmap".to_owned(),
            ]
        );
        assert!(parse_mac_feed("version: 2026.7.20\nfiles: []\n").is_err());
        assert!(mac_feed_references(&feed).is_err());
        let wrong_hash = format!("{}AA==", "A".repeat(84));
        let wrong = feed.replace(&hash, &wrong_hash);
        assert!(verify_feed_entry("stable-mac.yml", &wrong, &zip).is_err());
    }

    #[test]
    fn candidate_manifest_checks_receipts_and_local_digests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let payload = b"artifact-bytes";
        fs::write(root.join("Hermes.zip"), payload).unwrap();
        let sha = sha256_hex(payload);
        let manifest = serde_json::json!({
            "schema": 2,
            "tag": "v0.19.0",
            "commit": "abcdef1234567890abcdef1234567890abcdef12",
            "archive": "v0.19.0",
            "files": [{
                "path": "Hermes.zip",
                "url": "https://example.com/releases/tag/v0.19.0/Hermes.zip",
                "size": payload.len(),
                "sha256": sha
            }],
            "packages": [{
                "platform": "macos",
                "arch": "arm64",
                "tag": "v0.19.0",
                "commit": "abcdef1234567890abcdef1234567890abcdef12",
                "artifact": {
                    "url": "https://example.com/releases/tag/v0.19.0/Hermes.zip",
                    "sha256": sha
                }
            }]
        });
        let manifest_path = root.join("release-candidates.json");
        fs::write(&manifest_path, manifest.to_string()).unwrap();
        verify_candidate_manifest(root, &manifest_path, "https://example.com").unwrap();

        fs::write(root.join("Hermes.zip"), b"tampered").unwrap();
        assert!(
            verify_candidate_manifest(root, &manifest_path, "https://example.com")
                .unwrap_err()
                .to_string()
                .contains("mismatch")
        );

        let mut traversal = manifest.clone();
        traversal["files"][0]["path"] = serde_json::json!("../evil.zip");
        fs::write(&manifest_path, traversal.to_string()).unwrap();
        assert!(verify_candidate_manifest(root, &manifest_path, "https://example.com").is_err());

        fs::write(root.join("Hermes.zip"), payload).unwrap();
        let mut bad_pkg = manifest.clone();
        bad_pkg["packages"][0]["artifact"]["sha256"] = serde_json::json!("0".repeat(64));
        fs::write(&manifest_path, bad_pkg.to_string()).unwrap();
        assert!(
            verify_candidate_manifest(root, &manifest_path, "https://example.com")
                .unwrap_err()
                .to_string()
                .contains("Package receipts differ")
        );
    }

    #[test]
    fn release_channel_rejects_commit_tags_and_calver() {
        assert_eq!(release_channel_for_tag("v0.19.0").unwrap(), "stable");
        assert_eq!(
            release_channel_for_tag("canary.20260101T120000Z-v0.19.0").unwrap(),
            "canary"
        );
        assert!(release_channel_for_tag("commit.20260101T120000Z-v0.19.0").is_err());
        assert!(release_channel_for_tag("v2026.7.20").is_err());
    }
}
