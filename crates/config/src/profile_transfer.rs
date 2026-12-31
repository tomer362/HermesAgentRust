//! Profile export/import (`hermes_cli/profiles.py` export/import + `profiles_initialization.py`
//! + `profiles_export_scrub.py`).
//!
//! Archives are deterministic `.tar.gz` files with one top-level profile directory. Export drops
//! credential stores at every depth, applies the default-profile root allow-list, and runs the
//! caller's secret-redaction pass over surviving text files. Import extracts into a hidden
//! `0700` staging directory beside the target with path-traversal, link-escape and member-type
//! guards, drops machine runtime trees, tightens `config.yaml`/`.env`, repairs missing identity
//! files and publishes with one rename (a racing publish wins cleanly).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde_json::Value;

use crate::profile_create::exists_message;
use crate::profiles::{DEFAULT, Profiles, normalize};

const DEFAULT_EXPORT_INCLUDE_ROOT: [&str; 25] = [
    "config.yaml",
    "SOUL.md",
    "MEMORY.md",
    "USER.md",
    "todo.json",
    "system_prompt.md",
    "AGENTS.md",
    "CLAUDE.md",
    ".cursorrules",
    "desktop.json",
    "skills",
    "cron",
    "scripts",
    "sessions",
    "plugins",
    "memories",
    "knowledge",
    "preferences",
    ".env.example",
    "profile.yaml",
    "mcp.json",
    "distribution.yaml",
    "kanban.db",
    "kanban",
    "import-sync.json",
];

const PM_RUNTIME_ROOT_DIRS: [&str; 3] = ["installs", "tools", "cache"];
const IMPORT_RUNTIME_ROOTS: [&str; 15] = [
    "installs",
    "tools",
    "cache",
    ".hermes-runtime",
    "node",
    "hermes-agent",
    ".worktrees",
    "profiles",
    "bin",
    "node_modules",
    "models",
    "runtimes",
    "portal-recovery",
    "lost+found",
    "backend_migration",
];

/// Single path components that are credential stores anywhere in a profile tree.
const CREDENTIAL_COMPONENTS: [&str; 20] = [
    "auth.json",
    ".env",
    ".op.env",
    ".envrc",
    "npmrc",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_oauth_pending.json",
    "google_client_secret.json",
    "google_chat_user_tokens",
    "google_chat_user_client_secret.json",
    "google_chat_user_oauth_pending.json",
    "google_chat_user_token.json",
    "google_chat_user_oauth_pending",
    "slack_tokens.json",
    "honcho.json",
    "mem0.json",
    "gateway-connections.json",
    "gateway-connection-tokens.json",
    "backend_migration.json",
];

/// Dotted/relative credential stores: matched as a leading profile-relative prefix or as trailing
/// components at any depth (OS credential dirs inside skills or plugins).
const CREDENTIAL_PATHS: [&[&str]; 42] = [
    &["auth", "google_oauth.json"],
    &["webhook_subscriptions.json"],
    &["teams_pipeline_store.json"],
    &["mcp-tokens"],
    &["vault"],
    &["pairing"],
    &["platforms", "pairing"],
    &["whatsapp", "session"],
    &["platforms", "whatsapp", "session"],
    &["matrix", "store"],
    &["platforms", "matrix", "store"],
    &["backend_migration"],
    &["browser-profile"],
    &["browser_auth"],
    &["bot-desktop"],
    &["webapp"],
    &["browser-profiles"],
    &["browser_profiles"],
    &["feishu_comment_pairing.json"],
    &["bws_cache.json"],
    &["bws_cache.enc.json"],
    &["op_cache.json"],
    &["photon-sidecar.json"],
    &["cache", "bws_cache.json"],
    &["cache", "bws_cache.enc.json"],
    &["cache", "op_cache.json"],
    &["runtime", "photon-sidecar.json"],
    &["workspace", "meetings", "node_token.json"],
    &["weixin", "accounts"],
    &[".copilot_jwt.json"],
    &["proxy"],
    &["chrome-debug"],
    &["home"],
    &["backups"],
    &["state-snapshots"],
    &["auth.lock"],
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
];

const OS_CREDENTIAL_PATHS: [&[&str]; 3] = [&[".config", "gh"], &[".config", "gcloud"], &[".ssh"]];

const REDACT_SUFFIXES: [&str; 28] = [
    ".md",
    ".txt",
    ".yaml",
    ".yml",
    ".json",
    ".jsonl",
    ".toml",
    ".ini",
    ".cfg",
    ".conf",
    ".py",
    ".sh",
    ".bash",
    ".zsh",
    ".js",
    ".ts",
    ".tsx",
    ".jsx",
    ".css",
    ".html",
    ".xml",
    ".csv",
    ".env",
    ".example",
    ".bak",
    ".log",
    ".lock",
    ".properties",
];

fn fold_parts(parts: &[String]) -> Vec<String> {
    parts.iter().map(|part| part.to_lowercase()).collect()
}

fn is_store_copy(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower.starts_with("auth.json.") || lower.starts_with(".env.bak") {
        return true;
    }
    if let Some(rest) = lower
        .strip_prefix("gateway-connection-tokens.json.")
        .or_else(|| lower.strip_prefix("gateway-connections.json."))
        .or_else(|| lower.strip_prefix("gateway-connection.json."))
    {
        return !rest.is_empty();
    }
    if let Some(rest) = lower.strip_prefix("config.yaml.bak-") {
        if rest.starts_with("pre-migrate-") {
            return true;
        }
        // ``bak-YYYYMMDDTHHMMSSZ`` optionally followed by ``.N``.
        let stamp = rest.split('.').next().unwrap_or(rest);
        let bytes = stamp.as_bytes();
        if bytes.len() == 16 && bytes[8] == b't' && bytes[15] == b'z' {
            return bytes[..8].iter().all(u8::is_ascii_digit)
                && bytes[9..15].iter().all(u8::is_ascii_digit);
        }
    }
    if let Some(rest) = lower.strip_prefix("config.yaml.bak.") {
        return !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit());
    }
    if let Some(rest) = lower.strip_prefix("config.yaml.corrupt.") {
        return !rest.is_empty();
    }
    false
}

/// Upstream `profile_path_is_private` + `_export_credential_entries`: true when the relative
/// profile path is (or is below) a credential store, or contains an OS credential directory.
pub fn is_credential_path(parts: &[String]) -> bool {
    if parts.is_empty() {
        return false;
    }
    let folded = fold_parts(parts);
    if folded.len() == 1 && is_store_copy(&folded[0]) {
        return true;
    }
    if folded
        .iter()
        .any(|part| CREDENTIAL_COMPONENTS.contains(&part.as_str()) || is_store_copy(part))
    {
        return true;
    }
    for path in CREDENTIAL_PATHS {
        if folded.len() >= path.len() && folded[..path.len()] == *path {
            return true;
        }
    }
    // Credential stores nested at any depth (e.g. a skill copied from a home directory).
    for index in 0..folded.len() {
        for path in CREDENTIAL_PATHS {
            if folded.len() >= index + path.len() && folded[index..index + path.len()] == *path {
                return true;
            }
        }
    }
    for path in OS_CREDENTIAL_PATHS {
        for index in 0..folded.len() {
            if folded.len() >= index + path.len() && folded[index..index + path.len()] == *path {
                return true;
            }
        }
    }
    false
}

fn is_non_exportable(path: &Path, name: &str) -> bool {
    if name == "__pycache__"
        || [".sock", ".tmp", ".pyc", ".pyo"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
    {
        return true;
    }
    match fs::symlink_metadata(path) {
        Err(_) => true,
        Ok(metadata) => {
            let kind = metadata.file_type();
            !(kind.is_file() || kind.is_dir() || kind.is_symlink())
        }
    }
}

fn should_redact_export_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == ".cursorrules"
        || lower.ends_with(".env.example")
        || lower.starts_with("config.yaml.")
        || REDACT_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
}

fn masked_envelopes(node: Value) -> Value {
    match node {
        Value::Array(items) => Value::Array(items.into_iter().map(masked_envelopes).collect()),
        Value::Object(map) => {
            if map.len() == 2
                && map.get("encoding").is_some()
                && map.get("value").is_some_and(Value::is_string)
            {
                let mut masked = map;
                let non_empty = masked
                    .get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty());
                if non_empty {
                    masked.insert("value".to_owned(), Value::String("***".to_owned()));
                    return Value::Object(masked);
                }
                return Value::Object(masked);
            }
            Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, masked_envelopes(value)))
                    .collect(),
            )
        }
        other => other,
    }
}

/// Mask Hermes `{"encoding", "value"}` secret envelopes in a JSON document.
pub fn mask_secret_envelopes(text: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return text.to_owned();
    };
    let masked = masked_envelopes(value.clone());
    if masked == value {
        return text.to_owned();
    }
    serde_json::to_string_pretty(&masked).unwrap_or_else(|_| text.to_owned())
}

fn scrub_text(text: &str, scrub: &dyn Fn(&str) -> String) -> String {
    scrub(&mask_secret_envelopes(text))
}

fn normalize_archive_parts(name: &str) -> Result<Vec<String>> {
    ensure!(
        !name.is_empty() && !name.contains('\0'),
        "Unsafe archive member path: {name}"
    );
    let normalized = name.replace('\\', "/");
    let bytes = normalized.as_bytes();
    if normalized.starts_with('/')
        || (bytes.len() >= 2 && bytes[1] == b':')
        || name.starts_with("\\\\")
    {
        bail!("Unsafe archive member path: {name}");
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        ensure!(part != "..", "Unsafe archive member path: {name}");
        parts.push(part.to_owned());
    }
    ensure!(!parts.is_empty(), "Unsafe archive member path: {name}");
    Ok(parts)
}

// --- minimal ustar/PAX tar.gz writer + reader -----------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
enum TarKind {
    File(Vec<u8>),
    Dir,
    Symlink(String),
}

#[derive(Clone, Debug)]
struct ArchiveEntry {
    name: String,
    kind: TarKind,
    mode: u32,
}

fn write_octal(field: &mut [u8], value: u64) {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    let bytes = text.as_bytes();
    if bytes.len() <= width {
        let padded = format!("{:0>width$}", text);
        field[..width].copy_from_slice(&padded.as_bytes()[..width]);
    } else {
        field[..width].copy_from_slice(&bytes[bytes.len() - width..]);
    }
    field[width] = 0;
}

fn write_bytes(field: &mut [u8], text: &str) {
    let bytes = text.as_bytes();
    let length = bytes.len().min(field.len());
    field[..length].copy_from_slice(&bytes[..length]);
}

fn tar_header(
    name: &str,
    prefix: &str,
    mode: u32,
    size: u64,
    typeflag: u8,
    linkname: &str,
    mtime: u64,
) -> [u8; 512] {
    let mut header = [0u8; 512];
    write_bytes(&mut header[0..100], name);
    write_octal(&mut header[100..108], u64::from(mode & 0o7777));
    write_octal(&mut header[108..116], 0);
    write_octal(&mut header[116..124], 0);
    write_octal(&mut header[124..136], size);
    write_octal(&mut header[136..148], mtime);
    header[148..156].fill(b' ');
    header[156] = typeflag;
    write_bytes(&mut header[157..257], linkname);
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    write_octal(&mut header[329..337], 0);
    write_octal(&mut header[337..345], 0);
    write_bytes(&mut header[345..500], prefix);
    let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let text = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(text.as_bytes());
    header
}

fn pax_record(key: &str, value: &str) -> String {
    let body = format!(" {key}={value}\n");
    let mut length = body.len() + 1;
    loop {
        let rendered = format!("{length}{body}");
        if rendered.len() == length {
            return rendered;
        }
        length = rendered.len();
    }
}

fn split_ustar_name(name: &str) -> Option<(&str, &str)> {
    let bytes = name.as_bytes();
    if bytes.len() <= 100 {
        return Some((name, ""));
    }
    if bytes.len() > 256 {
        return None;
    }
    for index in (0..bytes.len()).rev() {
        if bytes[index] == b'/' {
            let prefix = &name[..index];
            let rest = &name[index + 1..];
            if !prefix.is_empty() && prefix.len() <= 155 && !rest.is_empty() && rest.len() <= 100 {
                return Some((rest, prefix));
            }
        }
    }
    None
}

fn write_tar_entry(out: &mut Vec<u8>, entry: &ArchiveEntry) {
    let (size, typeflag, linkname): (u64, u8, &str) = match &entry.kind {
        TarKind::File(data) => (data.len() as u64, b'0', ""),
        TarKind::Dir => (0, b'5', ""),
        TarKind::Symlink(target) => (0, b'2', target.as_str()),
    };
    let mut pax = String::new();
    if split_ustar_name(&entry.name).is_none() {
        pax.push_str(&pax_record("path", &entry.name));
    }
    if linkname.len() > 100 {
        pax.push_str(&pax_record("linkpath", linkname));
    }
    if !pax.is_empty() {
        let pax_name = format!("PaxHeaders.0/{}", entry.name.replace('/', "_"));
        let pax_name: String = pax_name.chars().take(100).collect();
        let header = tar_header(&pax_name, "", 0o644, pax.len() as u64, b'x', "", 0);
        out.extend_from_slice(&header);
        out.extend_from_slice(pax.as_bytes());
        let pad = (512 - (pax.len() % 512)) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    let (name, prefix) = match split_ustar_name(&entry.name) {
        Some((name, prefix)) => (name.to_owned(), prefix.to_owned()),
        None => {
            let truncated: String = entry.name.chars().take(100).collect();
            (truncated, String::new())
        }
    };
    let link: String = linkname.chars().take(100).collect();
    let header = tar_header(&name, &prefix, entry.mode, size, typeflag, &link, 0);
    out.extend_from_slice(&header);
    if let TarKind::File(data) = &entry.kind {
        out.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }
}

fn parse_octal(field: &[u8]) -> u64 {
    let text = field
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect::<Vec<_>>();
    let text = String::from_utf8_lossy(&text);
    let trimmed = text.trim();
    u64::from_str_radix(trimmed, 8).unwrap_or(0)
}

fn parse_pax(data: &[u8], path: &mut Option<String>, link: &mut Option<String>) {
    let text = String::from_utf8_lossy(data);
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        let Some(space) = rest.find(' ') else {
            break;
        };
        let Ok(length) = rest[..space].trim().parse::<usize>() else {
            break;
        };
        if length == 0 || length > rest.len() {
            break;
        }
        let record = &rest[space + 1..length];
        let record = record.strip_suffix('\n').unwrap_or(record);
        if let Some((key, value)) = record.split_once('=') {
            match key {
                "path" => *path = Some(value.to_owned()),
                "linkpath" => *link = Some(value.to_owned()),
                _ => {}
            }
        }
        rest = &rest[length..];
    }
}

struct Member {
    parts: Vec<String>,
    kind: TarKind,
    mode: u32,
}

fn read_members(archive: &Path) -> Result<Vec<Member>> {
    let file = fs::File::open(archive)
        .with_context(|| format!("open profile archive {}", archive.display()))?;
    let mut decoder = GzDecoder::new(file);
    const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
    let mut limited = Read::by_ref(&mut decoder).take(MAX_ARCHIVE_BYTES + 1);
    let mut data = Vec::new();
    limited
        .read_to_end(&mut data)
        .context("read profile archive")?;
    ensure!(
        data.len() as u64 <= MAX_ARCHIVE_BYTES,
        "profile archive is too large (limit 1 GiB)"
    );
    let mut members = Vec::new();
    let mut offset = 0usize;
    let mut pending_path: Option<String> = None;
    let mut pending_link: Option<String> = None;
    let mut gnu_long_name: Option<String> = None;
    let mut gnu_long_link: Option<String> = None;
    let mut total_size = 0u64;
    let mut entries = 0usize;
    while offset + 512 <= data.len() {
        let header = &data[offset..offset + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        entries += 1;
        ensure!(entries <= 100_000, "profile archive has too many entries");
        let stored_checksum = parse_octal(&header[148..156]);
        let checksum: u64 = header
            .iter()
            .enumerate()
            .map(|(index, byte)| {
                if (148..156).contains(&index) {
                    u64::from(b' ')
                } else {
                    u64::from(*byte)
                }
            })
            .sum();
        ensure!(
            stored_checksum == checksum,
            "profile archive has a corrupt member header"
        );
        let name_bytes = &header[0..100];
        let name_end = name_bytes.iter().position(|byte| *byte == 0).unwrap_or(100);
        let mut name = String::from_utf8_lossy(&name_bytes[..name_end]).into_owned();
        if &header[257..263] == b"ustar\0" {
            let prefix = &header[345..500];
            let prefix_end = prefix.iter().position(|byte| *byte == 0).unwrap_or(155);
            if prefix_end > 0 {
                let prefix = String::from_utf8_lossy(&prefix[..prefix_end]);
                name = format!("{prefix}/{name}");
            }
        }
        let size = parse_octal(&header[124..136]);
        let mode = parse_octal(&header[100..108]) as u32;
        let typeflag = header[156];
        let link_bytes = &header[157..257];
        let link_end = link_bytes.iter().position(|byte| *byte == 0).unwrap_or(100);
        let linkname = String::from_utf8_lossy(&link_bytes[..link_end]).into_owned();
        let size_usize = usize::try_from(size).context("profile archive member too large")?;
        let data_start = offset + 512;
        let data_end = data_start
            .checked_add(size_usize)
            .context("profile archive size overflow")?;
        ensure!(
            data_end <= data.len(),
            "profile archive is truncated at {name}"
        );
        let payload = &data[data_start..data_end];
        offset = data_start + size_usize.div_ceil(512) * 512;
        match typeflag {
            b'x' => {
                parse_pax(payload, &mut pending_path, &mut pending_link);
                continue;
            }
            b'g' => continue,
            b'L' => {
                let text = String::from_utf8_lossy(payload);
                gnu_long_name = Some(text.trim_end_matches('\0').to_owned());
                continue;
            }
            b'K' => {
                let text = String::from_utf8_lossy(payload);
                gnu_long_link = Some(text.trim_end_matches('\0').to_owned());
                continue;
            }
            _ => {}
        }
        let effective_name = pending_path
            .take()
            .or_else(|| gnu_long_name.take())
            .unwrap_or(name);
        let effective_link = pending_link
            .take()
            .or_else(|| gnu_long_link.take())
            .unwrap_or(linkname);
        pending_path = None;
        pending_link = None;
        let parts = normalize_archive_parts(&effective_name)?;
        let kind = match typeflag {
            b'0' | 0 => {
                total_size = total_size.saturating_add(size);
                ensure!(
                    total_size <= MAX_ARCHIVE_BYTES,
                    "profile archive expands beyond the 1 GiB limit"
                );
                TarKind::File(payload.to_vec())
            }
            b'5' => TarKind::Dir,
            b'2' => TarKind::Symlink(effective_link),
            _ => bail!("Unsupported archive member type: {effective_name}"),
        };
        members.push(Member { parts, kind, mode });
    }
    Ok(members)
}

fn tar_gz_bytes(entries: &[ArchiveEntry]) -> Result<Vec<u8>> {
    let mut tar = Vec::new();
    for entry in entries {
        write_tar_entry(&mut tar, entry);
    }
    tar.extend(std::iter::repeat_n(0u8, 1024));
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(&tar)?;
    encoder.finish().context("compress profile archive")
}

fn write_archive_atomic(destination: &Path, entries: &[ArchiveEntry]) -> Result<()> {
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let bytes = tar_gz_bytes(entries)?;
    let mut staged = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("stage archive in {}", dir.display()))?;
    staged.write_all(&bytes).context("write profile archive")?;
    staged
        .as_file()
        .sync_all()
        .context("sync profile archive")?;
    staged
        .persist(destination)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", destination.display()))?;
    Ok(())
}

/// Resolve the managed export destination (`profile-exports/<name>-<timestamp>.tar.gz` under the
/// default root), falling back to a sibling/temp store outside Git checkouts and failing closed
/// when every candidate lies in a checkout.
pub fn get_profile_export_path(
    default_root: &Path,
    name: &str,
    timestamp: Option<&str>,
) -> Result<PathBuf> {
    let canon = normalize(name)?;
    let export_dir = profile_export_directory(default_root)?;
    fs::create_dir_all(&export_dir)
        .with_context(|| format!("create export directory {}", export_dir.display()))?;
    if fs::symlink_metadata(&export_dir).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        bail!(
            "Export directory {} is a symlink; refusing to write a profile archive through it. Provide an explicit output path.",
            export_dir.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(&export_dir)?;
        let uid = rustix::process::getuid().as_raw();
        if metadata.uid() != uid {
            bail!(
                "Export directory {} is owned by another user; refusing to write a profile archive there. Provide an explicit output path.",
                export_dir.display()
            );
        }
    }
    let stamp = timestamp
        .map(str::to_owned)
        .unwrap_or_else(|| chrono::Local::now().format("%Y%m%d-%H%M%S").to_string());
    Ok(export_dir.join(format!("{canon}-{stamp}.tar.gz")))
}

fn inside_git_checkout(path: &Path) -> bool {
    let Ok(resolved) = fs::canonicalize(path) else {
        // A missing directory: resolve the nearest existing ancestor, then check its chain.
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                return true;
            }
        }
        let Ok(resolved) = fs::canonicalize(&probe) else {
            return true;
        };
        return resolved
            .ancestors()
            .any(|candidate| candidate.join(".git").exists());
    };
    resolved
        .ancestors()
        .any(|candidate| candidate.join(".git").exists())
}

fn profile_export_directory(default_root: &Path) -> Result<PathBuf> {
    let candidate = default_root.join("profile-exports");
    if !inside_git_checkout(&candidate) {
        return Ok(candidate);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.push(home.join(".hermes-profile-exports"));
    }
    #[cfg(unix)]
    let suffix = format!("-{}", rustix::process::getuid().as_raw());
    #[cfg(not(unix))]
    let suffix = String::new();
    candidates.push(std::env::temp_dir().join(format!("hermes-profile-exports{suffix}")));
    for candidate in candidates {
        if !inside_git_checkout(&candidate) {
            return Ok(candidate);
        }
    }
    bail!(
        "No safe automatic export destination: every candidate directory is inside a Git checkout. Provide an explicit output path outside the checkout (CLI: -o /path/outside/repo/profile.tar.gz)."
    );
}

fn export_output_path(output: &Path) -> PathBuf {
    let text = output.to_string_lossy();
    let base = text
        .strip_suffix(".tar.gz")
        .or_else(|| text.strip_suffix(".tgz"))
        .unwrap_or(&text);
    PathBuf::from(format!("{base}.tar.gz"))
}

struct EntryCollector<'a> {
    source_root: PathBuf,
    canon: String,
    is_default: bool,
    scrub: &'a dyn Fn(&str) -> String,
    entries: Vec<ArchiveEntry>,
}

impl<'a> EntryCollector<'a> {
    fn rel_string(&self, rel: &[String]) -> String {
        let mut parts = Vec::with_capacity(rel.len() + 1);
        parts.push(self.canon.clone());
        parts.extend(rel.iter().cloned());
        parts.join("/")
    }

    fn walk(&mut self, directory: &Path, rel: &[String], depth: usize) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(directory)
            .with_context(|| format!("read {}", directory.display()))?
            .collect::<io::Result<_>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let from = entry.path();
            let mut child_rel = rel.to_vec();
            child_rel.push(name.clone());
            if is_non_exportable(&from, &name) {
                continue;
            }
            if depth == 0 {
                if self.is_default {
                    if !DEFAULT_EXPORT_INCLUDE_ROOT.contains(&name.as_str()) {
                        continue;
                    }
                } else if PM_RUNTIME_ROOT_DIRS.contains(&name.as_str()) {
                    continue;
                }
            }
            if self.is_default && matches!(name.as_str(), "package.json" | "package-lock.json") {
                continue;
            }
            if is_credential_path(&child_rel) {
                continue;
            }
            let metadata = match fs::symlink_metadata(&from) {
                Ok(metadata) => metadata,
                Err(_) => continue,
            };
            let file_type = metadata.file_type();
            let arc_name = self.rel_string(&child_rel);
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = if file_type.is_dir() { 0o755 } else { 0o644 };
            let junction = crate::profile_clone::junction_target(&from);
            if file_type.is_symlink() || junction.is_some() {
                let raw_target = match junction {
                    Some(target) => target,
                    None => fs::read_link(&from)
                        .with_context(|| format!("read link {}", from.display()))?,
                };
                let target_path = if raw_target.is_absolute() {
                    raw_target.clone()
                } else {
                    directory.join(&raw_target)
                };
                let inside = fs::canonicalize(&target_path)
                    .ok()
                    .filter(|resolved| resolved.starts_with(&self.source_root));
                let linkname = match (&inside, raw_target.to_str()) {
                    (Some(resolved), _) => {
                        let parent = from.parent().unwrap_or(&self.source_root);
                        let relative = path_relative(resolved, parent);
                        relative
                            .components()
                            .filter_map(|component| match component {
                                std::path::Component::Normal(part) => {
                                    Some(part.to_string_lossy().into_owned())
                                }
                                std::path::Component::ParentDir => Some("..".to_owned()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("/")
                    }
                    (None, Some(text)) => text.to_owned(),
                    (None, None) => continue,
                };
                if should_redact_export_file(&name)
                    && fs::metadata(&from).is_ok_and(|meta| meta.is_file())
                    && let Ok(bytes) = fs::read(&from)
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    let redacted = scrub_text(stripped, self.scrub);
                    if redacted != stripped {
                        self.entries.push(ArchiveEntry {
                            name: arc_name,
                            kind: TarKind::File(redacted.into_bytes()),
                            mode: 0o644,
                        });
                        continue;
                    }
                }
                self.entries.push(ArchiveEntry {
                    name: arc_name,
                    kind: TarKind::Symlink(linkname),
                    mode: 0o777,
                });
            } else if file_type.is_dir() {
                self.entries.push(ArchiveEntry {
                    name: arc_name,
                    kind: TarKind::Dir,
                    mode,
                });
                self.walk(&from, &child_rel, depth + 1)?;
            } else if file_type.is_file() {
                let mut data =
                    fs::read(&from).with_context(|| format!("read {}", from.display()))?;
                if should_redact_export_file(&name)
                    && let Ok(text) = String::from_utf8(data.clone())
                {
                    let stripped = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    let redacted = scrub_text(stripped, self.scrub);
                    if redacted != stripped {
                        data = redacted.into_bytes();
                    }
                }
                self.entries.push(ArchiveEntry {
                    name: arc_name,
                    kind: TarKind::File(data),
                    mode,
                });
            }
        }
        Ok(())
    }
}

fn path_relative(path: &Path, base: &Path) -> PathBuf {
    let path_parts: Vec<_> = path.components().collect();
    let base_parts: Vec<_> = base.components().collect();
    let mut common = 0;
    while common < path_parts.len()
        && common < base_parts.len()
        && path_parts[common] == base_parts[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for _ in common..base_parts.len() {
        out.push("..");
    }
    for part in &path_parts[common..] {
        out.push(part.as_os_str());
    }
    out
}

/// Export a profile to `<output>.tar.gz` (or the managed default path when `output` is `None`).
/// `scrub` is the secret-redaction pass (`hermes_tools::redact::redact_sensitive_text` in the CLI
/// and dashboard); it runs only on the archive copy and never mutates the live profile.
pub fn export_profile(
    profiles: &Profiles,
    name: &str,
    output: Option<&Path>,
    scrub: &dyn Fn(&str) -> String,
) -> Result<PathBuf> {
    export_profile_with_extra(profiles, name, output, scrub, &BTreeMap::new())
}

/// `export_profile` with caller-supplied extra text files written into the archive copy before
/// redaction (upstream `ProfileExport.extra_files`: relative archive path -> text content).
pub fn export_profile_with_extra(
    profiles: &Profiles,
    name: &str,
    output: Option<&Path>,
    scrub: &dyn Fn(&str) -> String,
    extra_files: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    let canon = normalize(name)?;
    let profile_dir = profiles.meta_dir(&canon)?;
    ensure!(
        profile_dir.is_dir(),
        "Profile '{canon}' is unavailable at {}",
        profile_dir.display()
    );
    let destination = match output {
        Some(path) => export_output_path(path),
        None => get_profile_export_path(profiles.state_root(), &canon, None)?,
    };
    let source_root = fs::canonicalize(&profile_dir)
        .with_context(|| format!("resolve profile directory {}", profile_dir.display()))?;
    let mut collector = EntryCollector {
        source_root: source_root.clone(),
        canon: canon.clone(),
        is_default: canon == DEFAULT,
        scrub,
        entries: Vec::new(),
    };
    #[cfg(unix)]
    let root_mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(&source_root)
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(0o700)
    };
    #[cfg(not(unix))]
    let root_mode = 0o755;
    collector.entries.push(ArchiveEntry {
        name: canon.clone(),
        kind: TarKind::Dir,
        mode: root_mode,
    });
    collector.walk(&source_root, &[], 0)?;
    for (raw_path, content) in extra_files {
        let parts = extra_file_parts(raw_path)?;
        let name = format!("{}/{}", collector.canon, parts.join("/"));
        if collector
            .entries
            .iter()
            .any(|entry| entry.name == name && matches!(entry.kind, TarKind::Dir))
        {
            bail!("Extra file '{raw_path}' collides with a directory in the profile archive");
        }
        collector.entries.retain(|entry| entry.name != name);
        let basename = parts.last().map(String::as_str).unwrap_or(raw_path);
        let data = if should_redact_export_file(basename) {
            let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
            scrub_text(stripped, scrub).into_bytes()
        } else {
            content.as_bytes().to_vec()
        };
        collector.entries.push(ArchiveEntry {
            name,
            kind: TarKind::File(data),
            mode: 0o644,
        });
    }
    write_archive_atomic(&destination, &collector.entries)?;
    Ok(destination)
}

fn extra_file_parts(raw: &str) -> Result<Vec<String>> {
    ensure!(!raw.contains('\0'), "Invalid extra file path: contains NUL");
    ensure!(
        !raw.contains('\\') && !raw.starts_with('/'),
        "Invalid extra file path: must be a relative POSIX path: {raw}"
    );
    let parts: Vec<String> = raw.split('/').map(str::to_owned).collect();
    ensure!(
        !parts.is_empty()
            && parts
                .iter()
                .all(|part| !part.is_empty() && part != "." && part != ".."),
        "Invalid extra file path: {raw}"
    );
    Ok(parts)
}

fn apply_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if mode == 0 { 0o644 } else { mode & 0o777 };
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn drop_other_access(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path) {
            let mode = metadata.permissions().mode() & 0o7777;
            if mode & 0o007 != 0 {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode & !0o007));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn tight_env(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn prepare_imported_tree(staged: &Path) -> Result<()> {
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && IMPORT_RUNTIME_ROOTS.contains(&name.as_str())
        {
            let path = entry.path();
            crate::profile_remove::remove_tree(&path)
                .with_context(|| format!("remove runtime entry {}", path.display()))?;
        }
    }
    let config = staged.join("config.yaml");
    if let Ok(metadata) = fs::symlink_metadata(&config) {
        ensure!(
            metadata.file_type().is_file(),
            "imported config.yaml must be a regular file"
        );
        drop_other_access(&config);
    }
    let env = staged.join(".env");
    if let Ok(metadata) = fs::symlink_metadata(&env) {
        if metadata.file_type().is_symlink() {
            let bytes = if env.is_file() {
                fs::read(&env).unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut staged_env = tempfile::NamedTempFile::new_in(staged)?;
            staged_env.write_all(&bytes)?;
            staged_env.as_file().sync_all().ok();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                staged_env
                    .as_file()
                    .set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            staged_env
                .persist(&env)
                .map_err(|error| error.error)
                .context("materialize imported .env")?;
        } else if metadata.file_type().is_file() {
            tight_env(&env);
        }
    }
    // A portable profile must still resolve after import: seed identity files that are absent,
    // then migrate an outdated config non-interactively before the profile is published.
    crate::profile_config::repair_identity_files(staged)?;
    crate::profile_config::migrate_profile_config_if_outdated(staged);
    Ok(())
}

fn lexical_join_inside(
    root_parts: &[&str],
    parent_parts: &[String],
    link_target: &str,
) -> Result<()> {
    let normalized = link_target.replace('\\', "/");
    let bytes = normalized.as_bytes();
    ensure!(
        !normalized.starts_with('/') && !(bytes.len() >= 2 && bytes[1] == b':'),
        "Archive symlink escapes the destination: {link_target}"
    );
    let mut stack: Vec<String> = parent_parts.to_vec();
    for part in normalized.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if stack.is_empty() {
                    bail!("Archive symlink escapes the destination: {link_target}");
                }
                stack.pop();
            }
            other => stack.push(other.to_owned()),
        }
    }
    let root_refs: Vec<&str> = root_parts.to_vec();
    if stack.len() < root_refs.len()
        || stack[..root_refs.len()]
            .iter()
            .map(String::as_str)
            .ne(root_refs.iter().copied())
    {
        bail!("Archive symlink escapes the destination: {link_target}");
    }
    Ok(())
}

/// Removes the hidden staging directory on every exit path, including read-only extracted files
/// (Windows refuses to unlink those) and failure before publish.
struct StagingTree {
    path: PathBuf,
}

impl Drop for StagingTree {
    fn drop(&mut self) {
        let _ = crate::profile_remove::remove_tree_with_retry(&self.path, 2, &|_| {});
    }
}

/// Import a profile archive. `name` overrides the archive's single top-level directory name.
pub fn import_profile(profiles: &Profiles, archive: &Path, name: Option<&str>) -> Result<PathBuf> {
    ensure!(archive.exists(), "Archive not found: {}", archive.display());
    let members = read_members(archive)?;
    let mut roots: BTreeSet<String> = BTreeSet::new();
    for member in &members {
        if member.parts.len() > 1 || matches!(member.kind, TarKind::Dir) {
            roots.insert(member.parts[0].clone());
        }
    }
    let explicit_name = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    if roots.len() != 1 {
        if explicit_name.is_none() {
            bail!(
                "Cannot determine profile name from archive. Specify it explicitly: hermes profile import <archive> --name <name>"
            );
        }
        bail!("Profile archive must contain exactly one top-level directory.");
    }
    let archive_root = roots.into_iter().next().context("archive root")?;
    let inferred = explicit_name.unwrap_or(archive_root.clone());
    let canon = normalize(&inferred)?;
    ensure!(
        canon != DEFAULT,
        "Cannot import as 'default' — that is the built-in root profile (~/.hermes). Specify a different name: hermes profile import <archive> --name <name>"
    );
    let _publish = crate::profile_create::publish_guard();
    let base = profiles.state_root().join("profiles");
    fs::create_dir_all(&base).with_context(|| format!("create {}", base.display()))?;
    let base = profiles.named_base()?;
    let target = base.join(&canon);
    if fs::symlink_metadata(&target).is_ok() {
        bail!("{}", exists_message(&canon));
    }
    let staging_temp = tempfile::Builder::new()
        .prefix(&format!(".{canon}.staging-"))
        .tempdir_in(&base)
        .context("create import staging directory")?;
    let staging_path = staging_temp.keep();
    let _staging = StagingTree {
        path: staging_path.clone(),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staging_path, fs::Permissions::from_mode(0o700))?;
    }
    // Extract regular files and directories first, deferring symlinks until all real entries
    // exist so no write can travel through an archive-created link.
    let mut links: Vec<(Vec<String>, String)> = Vec::new();
    let mut seen: BTreeSet<Vec<String>> = BTreeSet::new();
    let mut dir_modes: Vec<(Vec<String>, u32)> = Vec::new();
    for member in &members {
        if !seen.insert(member.parts.clone()) {
            bail!(
                "Profile archive repeats the member: {}",
                member.parts.join("/")
            );
        }
        let destination = staging_path.join(member.parts.iter().collect::<PathBuf>());
        match &member.kind {
            TarKind::Dir => {
                fs::create_dir_all(&destination).with_context(|| {
                    format!("create archive directory {}", destination.display())
                })?;
                dir_modes.push((member.parts.clone(), member.mode));
            }
            TarKind::File(data) => {
                if let Some(parent) = destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut options = fs::OpenOptions::new();
                options.write(true).create_new(true);
                let mut handle = options
                    .open(&destination)
                    .with_context(|| format!("create {}", destination.display()))?;
                handle.write_all(data)?;
                handle.sync_all().ok();
                apply_mode(&destination, member.mode);
            }
            TarKind::Symlink(link_target) => {
                links.push((member.parts.clone(), link_target.clone()));
            }
        }
    }
    for (parts, link_target) in &links {
        let destination = staging_path.join(parts.iter().collect::<PathBuf>());
        let normalized_target = link_target.replace('\\', "/");
        ensure!(
            !normalized_target.starts_with('/')
                && !(normalized_target.len() >= 2 && normalized_target.as_bytes()[1] == b':'),
            "Archive symlink escapes the destination: {}",
            parts.join("/")
        );
        lexical_join_inside(
            &[archive_root.as_str()],
            &parts[..parts.len() - 1],
            link_target,
        )?;
        // No link may be created through another archive link.
        let mut prefix = staging_path.clone();
        for part in &parts[..parts.len() - 1] {
            prefix.push(part);
            ensure!(
                !fs::symlink_metadata(&prefix).is_ok_and(|meta| meta.file_type().is_symlink()),
                "Archive symlink escapes the destination: {}",
                parts.join("/")
            );
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        ensure!(
            fs::symlink_metadata(&destination).is_err(),
            "Archive symlink collides with another member: {}",
            parts.join("/")
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&normalized_target, &destination)
                .with_context(|| format!("create archive symlink {}", destination.display()))?;
        }
        #[cfg(windows)]
        {
            let resolved = destination
                .parent()
                .map(|parent| parent.join(normalized_target.replace('/', "\\")))
                .unwrap_or_else(|| PathBuf::from(&normalized_target));
            if resolved.is_dir() {
                std::os::windows::fs::symlink_dir(&normalized_target, &destination)
            } else {
                std::os::windows::fs::symlink_file(&normalized_target, &destination)
            }
            .with_context(|| format!("create archive symlink {}", destination.display()))?;
        }
    }
    for (parts, mode) in dir_modes.into_iter().rev() {
        let destination = staging_path.join(parts.iter().collect::<PathBuf>());
        if fs::symlink_metadata(&destination).is_ok() {
            apply_mode(&destination, mode);
        }
    }
    let extracted = staging_path.join(&archive_root);
    ensure!(
        extracted.is_dir(),
        "Profile archive root is missing or invalid: {archive_root}"
    );
    // Final containment pass on the real resolved paths, after every link exists (a target such
    // as `y/../..` can only escape through another archive link).
    let resolved_root = fs::canonicalize(&extracted)?;
    for (parts, _) in &links {
        let destination = staging_path.join(parts.iter().collect::<PathBuf>());
        let Ok(resolved) = fs::canonicalize(&destination) else {
            continue; // dangling in-tree link: lexical containment already checked
        };
        ensure!(
            resolved.starts_with(&resolved_root),
            "Archive symlink escapes the destination: {}",
            parts.join("/")
        );
    }
    prepare_imported_tree(&extracted)?;
    if fs::symlink_metadata(&target).is_ok() {
        bail!("{}", exists_message(&canon));
    }
    match fs::rename(&extracted, &target) {
        Ok(()) => {}
        Err(_error) if fs::symlink_metadata(&target).is_ok() => {
            bail!("{}", exists_message(&canon));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("publish imported profile {canon}"));
        }
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn credential_paths_and_store_copies_are_recognized() {
        assert!(is_credential_path(&["auth.json".into()]));
        assert!(is_credential_path(&["gateway-connections.json".into()]));
        assert!(is_credential_path(&[
            "gateway-connection-tokens.json".into()
        ]));
        assert!(is_credential_path(
            &["gateway-connections.json.lock".into()]
        ));
        assert!(is_credential_path(&["backend_migration.json".into()]));
        assert!(is_credential_path(&[
            "skills".into(),
            "s".into(),
            ".ssh".into()
        ]));
        assert!(is_credential_path(&[
            "skills".into(),
            "s".into(),
            ".config".into(),
            "gh".into(),
            "hosts.yml".into()
        ]));
        assert!(is_credential_path(&[
            "config.yaml.bak-20260928T084018Z".into()
        ]));
        assert!(is_credential_path(&["auth.json.corrupt".into()]));
        assert!(is_credential_path(&[
            "platforms".into(),
            "pairing".into(),
            "approved.json".into()
        ]));
        assert!(!is_credential_path(&[
            "platforms".into(),
            "keep.json".into()
        ]));
        assert!(!is_credential_path(&["config.yaml.bak-my-note".into()]));
        assert!(!is_credential_path(&[
            "skills".into(),
            "s".into(),
            ".config".into(),
            "other".into()
        ]));
    }

    #[test]
    fn tar_gz_round_trips_files_dirs_and_symlinks() {
        let entries = vec![
            ArchiveEntry {
                name: "demo".into(),
                kind: TarKind::Dir,
                mode: 0o700,
            },
            ArchiveEntry {
                name: "demo/config.yaml".into(),
                kind: TarKind::File(b"model:\n  default: m\n".to_vec()),
                mode: 0o600,
            },
            ArchiveEntry {
                name: "demo/link".into(),
                kind: TarKind::Symlink("config.yaml".into()),
                mode: 0o777,
            },
            ArchiveEntry {
                name: format!("demo/{}.md", "a".repeat(120)),
                kind: TarKind::File(b"long name".to_vec()),
                mode: 0o644,
            },
        ];
        let bytes = tar_gz_bytes(&entries).unwrap();
        let dir = tempdir().unwrap();
        let archive = dir.path().join("profile.tar.gz");
        fs::write(&archive, bytes).unwrap();
        let members = read_members(&archive).unwrap();
        assert_eq!(members.len(), 4);
        assert_eq!(members[0].parts, vec!["demo"]);
        assert_eq!(members[2].kind, TarKind::Symlink("config.yaml".to_owned()));
        assert_eq!(members[3].parts[1].len(), 123);
    }

    #[test]
    fn secret_envelopes_are_masked_without_touching_other_json() {
        let text = r#"{"secret":{"encoding":"plain","value":"sk-real"},"name":"demo"}"#;
        let masked = mask_secret_envelopes(text);
        assert!(!masked.contains("sk-real"), "{masked}");
        assert!(masked.contains("\"value\": \"***\""), "{masked}");
        assert!(masked.contains("demo"), "{masked}");
        let untouched = r#"{"name":"demo"}"#;
        assert_eq!(mask_secret_envelopes(untouched), untouched);
    }

    #[test]
    fn path_traversal_member_names_are_rejected() {
        for bad in ["../escape", "/abs", "a/../../b", "C:/drive", "a\\..\\b", ""] {
            assert!(normalize_archive_parts(bad).is_err(), "{bad}");
        }
        assert_eq!(
            normalize_archive_parts("demo/a//b").unwrap(),
            vec!["demo", "a", "b"]
        );
    }

    fn secret_scrub(text: &str) -> String {
        text.replace("sk-test-secret-123", "«redacted»")
    }

    #[test]
    fn export_excludes_credentials_scrubs_and_import_round_trips() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let source = profiles
            .create_with(
                "source",
                &crate::profile_create::CreateOptions {
                    no_skills: true,
                    ..crate::profile_create::CreateOptions::default()
                },
            )
            .unwrap();
        fs::write(
            source.join("config.yaml"),
            "model:\n  default: source-model\n",
        )
        .unwrap();
        fs::write(source.join("SOUL.md"), "Be careful.\n").unwrap();
        fs::write(source.join("AGENTS.md"), "Follow the rules.\n").unwrap();
        fs::write(source.join("profile.yaml"), "display_name: Source\n").unwrap();
        fs::write(source.join("desktop.json"), "{\"theme\":\"dark\"}\n").unwrap();
        fs::write(
            source.join(".env"),
            "OPENROUTER_API_KEY=sk-test-secret-123\n",
        )
        .unwrap();
        fs::write(source.join("auth.json"), "{\"providers\":{}}\n").unwrap();
        fs::write(source.join("config.yaml.bak"), "old").unwrap();
        fs::write(
            source.join("gateway-connections.json"),
            "{\"gateways\":[]}\n",
        )
        .unwrap();
        fs::write(source.join("gateway-connection-tokens.json"), "{}\n").unwrap();
        fs::write(source.join("backend_migration.json"), "{}\n").unwrap();
        fs::write(source.join("kanban.db"), "board\n").unwrap();
        fs::create_dir_all(source.join("kanban/boards")).unwrap();
        fs::write(source.join("kanban/boards/tasks.json"), "[]\n").unwrap();
        fs::write(
            source.join("import-sync.json"),
            "{\"version\":1,\"agents\":{}}\n",
        )
        .unwrap();
        fs::create_dir_all(source.join("memories")).unwrap();
        fs::write(source.join("memories/MEMORY.md"), "remember this\n").unwrap();
        fs::create_dir_all(source.join("skills/demo")).unwrap();
        fs::write(
            source.join("skills/demo/SKILL.md"),
            "Use OPENROUTER_API_KEY=sk-test-secret-123\n",
        )
        .unwrap();
        fs::create_dir_all(source.join("skills/demo/.ssh")).unwrap();
        fs::write(source.join("skills/demo/.ssh/id_rsa"), "private\n").unwrap();
        fs::create_dir_all(source.join("vault")).unwrap();
        fs::write(source.join("vault/vault.key"), "key\n").unwrap();

        let out_dir = tempdir().unwrap();
        let archive = export_profile(
            &profiles,
            "source",
            Some(&out_dir.path().join("source.tar.gz")),
            &secret_scrub,
        )
        .unwrap();
        assert!(archive.is_file());
        let members = read_members(&archive).unwrap();
        let names: BTreeSet<String> = members
            .iter()
            .map(|member| member.parts.join("/"))
            .collect();
        assert!(names.contains("source/config.yaml"), "{names:?}");
        assert!(names.contains("source/SOUL.md") && names.contains("source/AGENTS.md"));
        assert!(names.contains("source/memories/MEMORY.md"));
        assert!(!names.contains("source/.env"), "{names:?}");
        assert!(!names.contains("source/auth.json"), "{names:?}");
        assert!(
            !names.contains("source/gateway-connections.json")
                && !names.contains("source/gateway-connection-tokens.json")
                && !names.contains("source/backend_migration.json"),
            "{names:?}"
        );
        assert!(names.contains("source/kanban.db"), "{names:?}");
        assert!(
            names.contains("source/kanban/boards/tasks.json"),
            "{names:?}"
        );
        assert!(names.contains("source/import-sync.json"), "{names:?}");
        assert!(!names.iter().any(|name| name.contains(".ssh")), "{names:?}");
        assert!(
            !names.iter().any(|name| name.starts_with("source/vault")),
            "{names:?}"
        );
        let skill = members
            .iter()
            .find(|member| member.parts == ["source", "skills", "demo", "SKILL.md"])
            .unwrap();
        let TarKind::File(data) = &skill.kind else {
            panic!("skill file is regular");
        };
        assert!(!String::from_utf8_lossy(data).contains("sk-test-secret-123"));
        // Live profile keeps its original secret.
        assert!(
            fs::read_to_string(source.join(".env"))
                .unwrap()
                .contains("sk-test-secret-123")
        );

        let imported = import_profile(&profiles, &archive, Some("copy")).unwrap();
        assert_eq!(imported, root.join("profiles/copy"));
        assert_eq!(
            fs::read_to_string(imported.join("config.yaml")).unwrap(),
            "model:\n  default: source-model\n"
        );
        assert_eq!(
            fs::read_to_string(imported.join("AGENTS.md")).unwrap(),
            "Follow the rules.\n"
        );
        assert!(imported.join("memories/MEMORY.md").is_file());
        assert!(imported.join("profile.yaml").is_file());
        assert!(imported.join("desktop.json").is_file());
        assert!(!imported.join("vault").exists());
        assert!(imported.join(".env").is_file());
        assert!(
            !fs::read_to_string(imported.join("skills/demo/SKILL.md"))
                .unwrap()
                .contains("sk-test-secret-123")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(imported.join(".env"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(imported.join("config.yaml"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o007,
                0
            );
        }

        // Collision refuses without touching the existing profile.
        let error = import_profile(&profiles, &archive, Some("source")).unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert!(source.join("AGENTS.md").is_file());
        // Import as default is refused.
        assert!(import_profile(&profiles, &archive, Some("default")).is_err());
    }

    #[test]
    fn default_export_uses_the_root_allow_list_and_drops_containers() {
        let state = tempdir().unwrap();
        let profiles = Profiles::at(state.path().to_path_buf()).unwrap();
        fs::write(state.path().join("config.yaml"), "model:\n  default: m\n").unwrap();
        fs::write(state.path().join("SOUL.md"), "soul").unwrap();
        fs::write(state.path().join("AGENTS.md"), "agents").unwrap();
        fs::write(state.path().join(".env"), "OPENROUTER_API_KEY=secret\n").unwrap();
        fs::write(state.path().join("unrelated.txt"), "not profile data").unwrap();
        fs::write(state.path().join("package.json"), "{}").unwrap();
        fs::create_dir_all(state.path().join("memories")).unwrap();
        fs::write(state.path().join("memories/MEMORY.md"), "m").unwrap();
        fs::write(state.path().join("kanban.db"), "board").unwrap();
        fs::create_dir_all(state.path().join("kanban/boards")).unwrap();
        fs::write(state.path().join("kanban/boards/tasks.json"), "[]").unwrap();
        fs::write(
            state.path().join("import-sync.json"),
            "{\"version\":1,\"agents\":{}}",
        )
        .unwrap();
        fs::write(state.path().join("gateway-connections.json"), "{}").unwrap();
        fs::write(state.path().join("gateway-connection-tokens.json"), "{}").unwrap();
        fs::write(state.path().join("backend_migration.json"), "{}").unwrap();
        fs::create_dir_all(state.path().join("home/.ssh")).unwrap();
        fs::write(state.path().join("home/.ssh/id_rsa"), "key").unwrap();
        let out_dir = tempdir().unwrap();
        let archive = export_profile(
            &profiles,
            "default",
            Some(&out_dir.path().join("default.tgz")),
            &|text| text.to_owned(),
        )
        .unwrap();
        assert_eq!(archive, out_dir.path().join("default.tar.gz"));
        let members = read_members(&archive).unwrap();
        let names: BTreeSet<String> = members
            .iter()
            .map(|member| member.parts.join("/"))
            .collect();
        assert!(names.contains("default/config.yaml"), "{names:?}");
        assert!(names.contains("default/AGENTS.md"));
        assert!(names.contains("default/memories/MEMORY.md"));
        assert!(names.contains("default/kanban.db"), "{names:?}");
        assert!(
            names.contains("default/kanban/boards/tasks.json"),
            "{names:?}"
        );
        assert!(names.contains("default/import-sync.json"), "{names:?}");
        assert!(
            !names.contains("default/gateway-connections.json"),
            "{names:?}"
        );
        assert!(
            !names
                .iter()
                .any(|name| name.contains("gateway-connection-tokens")
                    || name.contains("backend_migration.json")),
            "{names:?}"
        );
        assert!(!names.contains("default/.env"), "{names:?}");
        assert!(!names.contains("default/unrelated.txt"), "{names:?}");
        assert!(!names.iter().any(|name| name.contains("home/.ssh")));
        assert!(!names.contains("default/package.json"));
        assert_eq!(
            get_profile_export_path(state.path(), "default", Some("20260101-000000"))
                .unwrap()
                .file_name()
                .and_then(|name| name.to_str()),
            Some("default-20260101-000000.tar.gz")
        );
    }

    #[test]
    fn import_refuses_escaping_symlinks_and_traversal_members() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let outside = tempdir().unwrap();
        fs::write(outside.path().join("secret"), "outside").unwrap();
        let entries = vec![
            ArchiveEntry {
                name: "evil".into(),
                kind: TarKind::Dir,
                mode: 0o755,
            },
            ArchiveEntry {
                name: "evil/escape".into(),
                kind: TarKind::Symlink("../../outside/secret".into()),
                mode: 0o777,
            },
        ];
        let archive = state.path().join("evil.tar.gz");
        fs::write(&archive, tar_gz_bytes(&entries).unwrap()).unwrap();
        let error = import_profile(&profiles, &archive, Some("evil")).unwrap_err();
        assert!(error.to_string().contains("symlink escapes"), "{error}");
        assert!(!state.path().join("profiles/evil").exists());
        let leftovers: Vec<_> = fs::read_dir(state.path().join("profiles"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".staging-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");

        let entries = vec![ArchiveEntry {
            name: "../escape".into(),
            kind: TarKind::File(b"x".to_vec()),
            mode: 0o644,
        }];
        let archive = state.path().join("traversal.tar.gz");
        fs::write(&archive, tar_gz_bytes(&entries).unwrap()).unwrap();
        assert!(import_profile(&profiles, &archive, Some("bad")).is_err());
        assert!(!state.path().join("profiles/bad").exists());
    }
    #[test]
    fn failed_import_cleans_read_only_staging_tree() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let entries = vec![
            ArchiveEntry {
                name: "bad".into(),
                kind: TarKind::Dir,
                mode: 0o755,
            },
            ArchiveEntry {
                name: "bad/config.yaml".into(),
                kind: TarKind::Dir,
                mode: 0o755,
            },
            ArchiveEntry {
                name: "bad/ro".into(),
                kind: TarKind::Dir,
                mode: 0o555,
            },
            ArchiveEntry {
                name: "bad/ro/secret".into(),
                kind: TarKind::File(b"secret".to_vec()),
                mode: 0o444,
            },
        ];
        let archive = state.path().join("readonly.tar.gz");
        fs::write(&archive, tar_gz_bytes(&entries).unwrap()).unwrap();
        let error = import_profile(&profiles, &archive, Some("bad")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("config.yaml must be a regular file"),
            "{error}"
        );
        assert!(!root.join("profiles/bad").exists());
        let leftovers: Vec<_> = fs::read_dir(root.join("profiles"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".staging-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn import_name_inference_and_multi_root_errors_match_upstream_wording() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let entries = vec![
            ArchiveEntry {
                name: "one/a".into(),
                kind: TarKind::File(b"a".to_vec()),
                mode: 0o644,
            },
            ArchiveEntry {
                name: "two/b".into(),
                kind: TarKind::File(b"b".to_vec()),
                mode: 0o644,
            },
        ];
        let archive = state.path().join("multi.tar.gz");
        fs::write(&archive, tar_gz_bytes(&entries).unwrap()).unwrap();
        let error = import_profile(&profiles, &archive, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Cannot determine profile name from archive"),
            "{error}"
        );
        let error = import_profile(&profiles, &archive, Some("multi")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("exactly one top-level directory"),
            "{error}"
        );
        assert!(!root.join("profiles/multi").exists());

        let entries = vec![ArchiveEntry {
            name: "lone".into(),
            kind: TarKind::File(b"x".to_vec()),
            mode: 0o644,
        }];
        let archive = state.path().join("lone.tar.gz");
        fs::write(&archive, tar_gz_bytes(&entries).unwrap()).unwrap();
        assert!(
            import_profile(&profiles, &archive, None)
                .unwrap_err()
                .to_string()
                .contains("Cannot determine profile name from archive")
        );
        assert!(
            import_profile(&profiles, &archive, Some("lone"))
                .unwrap_err()
                .to_string()
                .contains("exactly one top-level directory")
        );
    }

    #[test]
    fn named_export_drops_uppercase_and_copy_credential_stores() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let source = profiles
            .create_with(
                "source",
                &crate::profile_create::CreateOptions {
                    no_skills: true,
                    ..crate::profile_create::CreateOptions::default()
                },
            )
            .unwrap();
        fs::write(source.join("config.yaml"), "model:\n  default: m\n").unwrap();
        for relative in [
            "auth.json.corrupt",
            ".env.bak-20260928T084018Z",
            "GOOGLE_CHAT_USER_TOKENS/upper.json",
            "home/.git-credentials",
            "webapp/session-token",
            "state-snapshots/snap/db",
            "skills/s/.config/gh/hosts.yml",
            "skills/s/.aws/credentials",
        ] {
            let path = source.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "secret").unwrap();
        }
        let kept = source.join("skills/s/.config/other/settings.json");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, "{}").unwrap();
        let out_dir = tempdir().unwrap();
        let archive = export_profile(
            &profiles,
            "source",
            Some(&out_dir.path().join("source.tar.gz")),
            &|text| text.to_owned(),
        )
        .unwrap();
        let names: BTreeSet<String> = read_members(&archive)
            .unwrap()
            .into_iter()
            .map(|member| member.parts.join("/"))
            .collect();
        assert!(names.contains("source/skills/s/.config/other/settings.json"));
        for gone in [
            "auth.json.corrupt",
            ".env.bak-20260928T084018Z",
            "GOOGLE_CHAT_USER_TOKENS/upper.json",
            "home/.git-credentials",
            "webapp/session-token",
            "state-snapshots/snap/db",
            "skills/s/.config/gh/hosts.yml",
            "skills/s/.aws/credentials",
        ] {
            assert!(
                !names.contains(&format!("source/{gone}")),
                "{gone} leaked: {names:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn export_materializes_redacted_symlink_without_touching_source() {
        let state = tempdir().unwrap();
        let root = fs::canonicalize(state.path()).unwrap();
        let profiles = Profiles::at(root.clone()).unwrap();
        let source = profiles
            .create_with(
                "source",
                &crate::profile_create::CreateOptions {
                    no_skills: true,
                    ..crate::profile_create::CreateOptions::default()
                },
            )
            .unwrap();
        fs::write(source.join("config.yaml"), "model:\n  default: m\n").unwrap();
        let outside = tempdir().unwrap();
        let secret_file = outside.path().join("skill.md");
        fs::write(&secret_file, "token sk-test-secret-123\n").unwrap();
        fs::create_dir_all(source.join("skills/linked")).unwrap();
        let link = source.join("skills/linked/SKILL.md");
        std::os::unix::fs::symlink(&secret_file, &link).unwrap();
        let out_dir = tempdir().unwrap();
        let archive = export_profile(
            &profiles,
            "source",
            Some(&out_dir.path().join("source.tar.gz")),
            &secret_scrub,
        )
        .unwrap();
        let member = read_members(&archive)
            .unwrap()
            .into_iter()
            .find(|member| member.parts.join("/") == "source/skills/linked/SKILL.md")
            .unwrap();
        let TarKind::File(data) = member.kind else {
            panic!("redacted symlink should materialize as a regular file");
        };
        let text = String::from_utf8(data).unwrap();
        assert!(
            !text.contains("sk-test-secret-123") && text.contains("«redacted»"),
            "{text}"
        );
        assert_eq!(
            fs::read_to_string(&secret_file).unwrap(),
            "token sk-test-secret-123\n"
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}
