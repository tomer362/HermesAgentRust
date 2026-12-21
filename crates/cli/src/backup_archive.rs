//! Minimal ZIP archive and manifest plumbing for full backups and restores.
//!
//! The port keeps a small self-contained ZIP reader/writer (stored or deflated entries, CRC-32
//! checked on read) rather than pulling in a full archive crate. Full backups carry a
//! `.hermes-backup-manifest.json` with per-file size and SHA-256 so restore can reject damaged or
//! tampered archives before touching the profile tree.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MANIFEST_NAME: &str = ".hermes-backup-manifest.json";
pub const MANIFEST_FORMAT: &str = "hermes-rust-backup";
pub const MANIFEST_VERSION: u32 = 1;
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackupManifest {
    pub format: String,
    pub version: u32,
    pub created_at: String,
    pub files: Vec<ManifestFile>,
}

impl BackupManifest {
    pub fn new(created_at: String, files: Vec<ManifestFile>) -> Self {
        Self {
            format: MANIFEST_FORMAT.to_owned(),
            version: MANIFEST_VERSION,
            created_at,
            files,
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Validate an archive-relative path and return its safe relative `PathBuf`.
///
/// Rejects absolute paths (POSIX and Windows drive spellings), backslashes, NUL bytes, empty
/// names and any `.`/`..` component.
pub fn safe_relative_path(name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || (name.len() >= 2 && name.as_bytes()[1] == b':')
    {
        bail!("unsafe archive path: {name:?}");
    }
    let mut out = PathBuf::new();
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => bail!("unsafe archive path: {name:?}"),
        }
    }
    if out.as_os_str().is_empty() {
        bail!("unsafe archive path: {name:?}");
    }
    Ok(out)
}

pub fn relative_archive_path(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)
        .context("path outside backup root")?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().context("non-UTF-8 path cannot be archived")?;
                parts.push(text);
            }
            _ => bail!("unsafe relative path {}", relative.display()),
        }
    }
    if parts.is_empty() {
        bail!("empty relative path");
    }
    Ok(parts.join("/"))
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, slot) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0xedb8_8320
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    let mut crc = 0xffff_ffffu32;
    for byte in data {
        crc = table[((crc ^ *byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

fn write_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn read_u16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// Build a ZIP archive in memory. Entry names are written in the given order.
pub fn encode_zip(entries: &[ArchiveEntry]) -> Result<Vec<u8>> {
    if entries.len() > u16::MAX as usize {
        bail!("too many files for a single backup archive (limit 65535)");
    }
    let mut output = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        if entry.name.is_empty() || entry.name.contains('\0') {
            bail!("invalid archive member name {:?}", entry.name);
        }
        let crc = crc32(&entry.data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(6));
        encoder.write_all(&entry.data)?;
        let compressed = encoder.finish()?;
        let method = if compressed.len() < entry.data.len() {
            8u16
        } else {
            0u16
        };
        let payload: &[u8] = if method == 8 {
            &compressed
        } else {
            &entry.data
        };
        let offset = u32::try_from(output.len()).context("backup archive exceeds 4 GiB")?;
        let compressed_size =
            u32::try_from(payload.len()).context("backup member exceeds 4 GiB")?;
        let uncompressed_size =
            u32::try_from(entry.data.len()).context("backup member exceeds 4 GiB")?;
        let name = entry.name.as_bytes();
        let name_len = u16::try_from(name.len()).context("archive member name too long")?;

        // Local file header.
        write_u32(&mut output, 0x0403_4b50);
        write_u16(&mut output, 20);
        write_u16(&mut output, 0x0800); // UTF-8 names
        write_u16(&mut output, method);
        write_u16(&mut output, 0); // fixed DOS time
        write_u16(&mut output, 0x0021); // 1980-01-01
        write_u32(&mut output, crc);
        write_u32(&mut output, compressed_size);
        write_u32(&mut output, uncompressed_size);
        write_u16(&mut output, name_len);
        write_u16(&mut output, 0);
        output.extend_from_slice(name);
        output.extend_from_slice(payload);

        // Central directory header.
        write_u32(&mut central, 0x0201_4b50);
        write_u16(&mut central, 0x0314); // made by Unix, version 2.0
        write_u16(&mut central, 20);
        write_u16(&mut central, 0x0800);
        write_u16(&mut central, method);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0x0021);
        write_u32(&mut central, crc);
        write_u32(&mut central, compressed_size);
        write_u32(&mut central, uncompressed_size);
        write_u16(&mut central, name_len);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0);
        write_u32(&mut central, 0o100600 << 16);
        write_u32(&mut central, offset);
        central.extend_from_slice(name);
    }
    let central_offset = u32::try_from(output.len()).context("backup archive exceeds 4 GiB")?;
    let central_size = u32::try_from(central.len()).context("central directory too large")?;
    output.extend_from_slice(&central);
    write_u32(&mut output, 0x0605_4b50);
    write_u16(&mut output, 0);
    write_u16(&mut output, 0);
    write_u16(&mut output, entries.len() as u16);
    write_u16(&mut output, entries.len() as u16);
    write_u32(&mut output, central_size);
    write_u32(&mut output, central_offset);
    write_u16(&mut output, 0);
    Ok(output)
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let start = data.len().saturating_sub(65_557);
    (start..=data.len() - 22)
        .rev()
        .find(|index| data.get(*index..*index + 4) == Some(&[0x50, 0x4b, 0x05, 0x06]))
}

/// Decode a ZIP archive, validating headers, sizes and CRC-32 for every member.
pub fn decode_zip(data: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let eocd =
        find_eocd(data).context("not a valid zip archive: missing end of central directory")?;
    let disk = read_u16(data, eocd + 4).context("truncated zip archive")?;
    let central_disk = read_u16(data, eocd + 6).context("truncated zip archive")?;
    if disk != 0 || central_disk != 0 {
        bail!("multi-disk zip archives are not supported");
    }
    let total = read_u16(data, eocd + 10).context("truncated zip archive")? as usize;
    let central_size = read_u32(data, eocd + 12).context("truncated zip archive")? as usize;
    let central_offset = read_u32(data, eocd + 16).context("truncated zip archive")? as usize;
    if total == u16::MAX as usize
        || central_size == u32::MAX as usize
        || central_offset == u32::MAX as usize
    {
        bail!("ZIP64 archives are not supported");
    }
    let central_end = central_offset
        .checked_add(central_size)
        .context("zip central directory offset overflow")?;
    if central_end > data.len() || central_end > eocd {
        bail!("zip central directory is out of bounds");
    }
    let mut entries = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut cursor = central_offset;
    for _ in 0..total {
        if read_u32(data, cursor) != Some(0x0201_4b50) {
            bail!("zip central directory entry is corrupt");
        }
        let flags = read_u16(data, cursor + 8).context("truncated zip entry")?;
        if flags & 1 != 0 {
            bail!("encrypted zip entries are not supported");
        }
        let method = read_u16(data, cursor + 10).context("truncated zip entry")?;
        let crc = read_u32(data, cursor + 16).context("truncated zip entry")?;
        let compressed_size = read_u32(data, cursor + 20).context("truncated zip entry")? as usize;
        let uncompressed_size =
            read_u32(data, cursor + 24).context("truncated zip entry")? as usize;
        let name_len = read_u16(data, cursor + 28).context("truncated zip entry")? as usize;
        let extra_len = read_u16(data, cursor + 30).context("truncated zip entry")? as usize;
        let comment_len = read_u16(data, cursor + 32).context("truncated zip entry")? as usize;
        let local_offset = read_u32(data, cursor + 42).context("truncated zip entry")? as usize;
        let name_start = cursor + 46;
        let name_end = name_start
            .checked_add(name_len)
            .context("zip member name overflow")?;
        let name_bytes = data
            .get(name_start..name_end)
            .context("truncated zip member name")?;
        let name = std::str::from_utf8(name_bytes)
            .context("zip member name is not valid UTF-8")?
            .to_owned();
        let next = name_end
            .checked_add(extra_len)
            .and_then(|value| value.checked_add(comment_len))
            .context("zip central directory overflow")?;
        if next > central_end {
            bail!("zip central directory entry overruns the directory");
        }
        cursor = next;
        if !seen.insert(name.clone()) {
            bail!("duplicate zip member: {name}");
        }
        if read_u32(data, local_offset) != Some(0x0403_4b50) {
            bail!("zip local header for {name} is corrupt");
        }
        let local_name_len =
            read_u16(data, local_offset + 26).context("truncated zip local header")? as usize;
        let local_extra_len =
            read_u16(data, local_offset + 28).context("truncated zip local header")? as usize;
        let local_name = data
            .get(local_offset + 30..local_offset + 30 + local_name_len)
            .context("truncated zip local name")?;
        if local_name != name_bytes {
            bail!("zip local name does not match central directory for {name}");
        }
        let payload_start = local_offset
            .checked_add(30)
            .and_then(|value| value.checked_add(local_name_len))
            .and_then(|value| value.checked_add(local_extra_len))
            .context("zip payload offset overflow")?;
        let payload_end = payload_start
            .checked_add(compressed_size)
            .context("zip payload size overflow")?;
        let payload = data
            .get(payload_start..payload_end)
            .context("truncated zip member payload")?;
        let decoded = match method {
            0 => payload.to_vec(),
            8 => {
                let mut decoder = DeflateDecoder::new(payload);
                let mut output = Vec::with_capacity(uncompressed_size.min(64 * 1024 * 1024));
                decoder
                    .read_to_end(&mut output)
                    .with_context(|| format!("zip member {name} failed to decompress"))?;
                output
            }
            _ => bail!("unsupported zip compression method {method} for {name}"),
        };
        if decoded.len() != uncompressed_size {
            bail!("zip member {name} size mismatch");
        }
        if crc32(&decoded) != crc {
            bail!("zip member {name} failed CRC-32 check");
        }
        if name.ends_with('/') {
            continue;
        }
        entries.insert(name, decoded);
    }
    Ok(entries)
}

/// Write bytes to `path` through a same-directory temp file and atomic rename.
pub fn atomic_write(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".hermes-write.")
        .suffix(".partial")
        .tempfile_in(parent)
        .with_context(|| format!("stage {}", path.display()))?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    match temporary.persist(path) {
        Ok(_) => Ok(()),
        Err(error) => Err(error.error).with_context(|| format!("publish {}", path.display())),
    }
}

/// Verify a SQLite database: minimum size, header magic, then a read-only integrity check.
pub fn verify_sqlite_file(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect SQLite database {}", path.display()))?;
    if !metadata.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let size = metadata.len();
    if size < 100 {
        bail!(
            "{} is too small ({size} bytes) to be a valid SQLite database",
            path.display()
        );
    }
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut header = [0u8; 16];
    file.read_exact(&mut header)
        .with_context(|| format!("read header of {}", path.display()))?;
    if &header != SQLITE_HEADER {
        bail!("{} is missing the SQLite header magic", path.display());
    }
    drop(file);
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open {} read-only", path.display()))?;
    let result: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .with_context(|| format!("run integrity_check on {}", path.display()))?;
    if !result.eq_ignore_ascii_case("ok") {
        bail!("{} failed SQLite integrity check: {result}", path.display());
    }
    Ok(())
}

/// Create a consistent snapshot of a SQLite database at `source` into `destination`.
///
/// Uses SQLite's `VACUUM INTO` so live WAL contents are captured without copying sidecars.
pub fn snapshot_sqlite_file(source: &Path, destination: &Path) -> Result<()> {
    if destination.exists() {
        fs::remove_file(destination)
            .with_context(|| format!("clear staged database {}", destination.display()))?;
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let destination_text = destination
        .to_str()
        .context("SQLite snapshot destination is not valid UTF-8")?;
    let connection = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .or_else(|_| Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY))
        .with_context(|| format!("open source database {}", source.display()))?;
    connection
        .execute("VACUUM INTO ?1", [destination_text])
        .with_context(|| format!("snapshot SQLite database {}", source.display()))?;
    drop(connection);
    verify_sqlite_file(destination)
        .with_context(|| format!("verify SQLite snapshot of {}", source.display()))?;
    Ok(())
}

pub fn is_sqlite_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".db") || lower.ends_with(".sqlite3")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trip_and_crc_tamper() {
        let entries = vec![
            ArchiveEntry {
                name: "a.txt".to_owned(),
                data: b"hello".to_vec(),
            },
            ArchiveEntry {
                name: "dir/b.bin".to_owned(),
                data: vec![0u8, 1, 2, 3, 4],
            },
        ];
        let encoded = encode_zip(&entries).unwrap();
        let decoded = decode_zip(&encoded).unwrap();
        assert_eq!(decoded.get("a.txt").unwrap(), b"hello");
        assert_eq!(decoded.get("dir/b.bin").unwrap(), &[0, 1, 2, 3, 4]);

        let mut tampered = encoded.clone();
        let position = tampered
            .windows(5)
            .position(|window| window == b"hello")
            .unwrap();
        tampered[position] ^= 0xff;
        assert!(decode_zip(&tampered).is_err());
    }

    #[test]
    fn unsafe_paths_are_rejected() {
        for name in ["../x", "/abs", "a/../../b", "a\\b", "C:/x", "", "a\0b"] {
            assert!(safe_relative_path(name).is_err(), "{name:?}");
        }
        assert_eq!(
            safe_relative_path("skills/demo/SKILL.md").unwrap(),
            PathBuf::from("skills/demo/SKILL.md")
        );
    }
}
