//! Minimal ZIP archive and manifest plumbing for full backups and restores.
//!
//! The port keeps a small self-contained ZIP reader/writer (stored or deflated entries, CRC-32
//! checked on read, ZIP64 for >65535 entries / >4 GiB offsets, bounded member sizes) rather than
//! pulling in a full archive crate. Full backups carry a `.hermes-backup-manifest.json` with
//! per-file size and SHA-256 so restore can reject damaged or tampered archives before touching
//! the profile tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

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
/// Bounded member count for one archive (protects the in-memory reader).
pub const MAX_ARCHIVE_ENTRIES: usize = 250_000;
/// Bounded uncompressed size for one archive member.
pub const MAX_MEMBER_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Bounded total expanded bytes across all members in one decode pass.
pub const MAX_TOTAL_EXPANDED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_SYMLINK_TYPE: u32 = 0o120000;

#[derive(Clone, Debug)]
pub struct ArchiveEntry {
    pub name: String,
    pub data: Vec<u8>,
    /// Unix permission bits (without the file-type bits) stored in the ZIP metadata.
    pub mode: Option<u32>,
    /// When true the member carries a symlink target in `data` and Unix symlink mode bits.
    pub symlink: bool,
}

impl ArchiveEntry {
    pub fn file(name: impl Into<String>, data: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            data,
            mode: None,
            symlink: false,
        }
    }

    #[cfg(test)]
    pub fn with_mode(mut self, mode: Option<u32>) -> Self {
        self.mode = mode;
        self
    }
}

/// One decoded archive member plus its Unix metadata.
#[derive(Clone, Debug)]
pub struct ZipMember {
    pub data: Vec<u8>,
    pub mode: Option<u32>,
    pub symlink: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    /// Source permission bits when the backup recorded them (optional for older manifests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Symlink target when this manifest entry is a symlink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink: Option<String>,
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

fn write_u64(out: &mut Vec<u8>, value: u64) {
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

fn read_u64(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// Build a ZIP archive in memory. Entry names are written in the given order.
///
/// Uses ZIP64 structures when the member count reaches 65535 or any size/offset exceeds 32 bits.
pub fn encode_zip(entries: &[ArchiveEntry]) -> Result<Vec<u8>> {
    if entries.len() > MAX_ARCHIVE_ENTRIES {
        bail!("too many files for a single backup archive (limit {MAX_ARCHIVE_ENTRIES})");
    }
    let mut output = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        if entry.name.is_empty() || entry.name.contains('\0') {
            bail!("invalid archive member name {:?}", entry.name);
        }
        let crc = crc32(&entry.data);
        let (method, compressed) = if entry.data.is_empty() {
            (0u16, Vec::new())
        } else {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(6));
            encoder.write_all(&entry.data)?;
            let compressed = encoder.finish()?;
            if compressed.len() < entry.data.len() {
                (8u16, compressed)
            } else {
                (0u16, Vec::new())
            }
        };
        let payload: &[u8] = if method == 8 {
            &compressed
        } else {
            &entry.data
        };
        let uncompressed_size = entry.data.len() as u64;
        let compressed_size = payload.len() as u64;
        let name = entry.name.as_bytes();
        let name_len = u16::try_from(name.len()).context("archive member name too long")?;
        let sizes_zip64 = uncompressed_size > u32::MAX as u64 || compressed_size > u32::MAX as u64;
        let offset = output.len() as u64;
        let offset_zip64 = offset > u32::MAX as u64;
        let entry_zip64 = sizes_zip64 || offset_zip64;
        let version_needed: u16 = if entry_zip64 { 45 } else { 20 };

        let mut local_extra = Vec::new();
        if sizes_zip64 {
            write_u16(&mut local_extra, 0x0001);
            write_u16(&mut local_extra, 16);
            write_u64(&mut local_extra, uncompressed_size);
            write_u64(&mut local_extra, compressed_size);
        }
        let local_extra_len =
            u16::try_from(local_extra.len()).context("archive extra field too long")?;

        // Local file header.
        write_u32(&mut output, 0x0403_4b50);
        write_u16(&mut output, version_needed);
        write_u16(&mut output, 0x0800); // UTF-8 names
        write_u16(&mut output, method);
        write_u16(&mut output, 0); // fixed DOS time
        write_u16(&mut output, 0x0021); // 1980-01-01
        write_u32(&mut output, crc);
        write_u32(
            &mut output,
            if sizes_zip64 {
                u32::MAX
            } else {
                compressed_size as u32
            },
        );
        write_u32(
            &mut output,
            if sizes_zip64 {
                u32::MAX
            } else {
                uncompressed_size as u32
            },
        );
        write_u16(&mut output, name_len);
        write_u16(&mut output, local_extra_len);
        output.extend_from_slice(name);
        output.extend_from_slice(&local_extra);
        output.extend_from_slice(payload);

        let mut central_extra = Vec::new();
        let mut zip64_fields = Vec::new();
        if sizes_zip64 {
            zip64_fields.push(uncompressed_size);
            zip64_fields.push(compressed_size);
        }
        if offset_zip64 {
            zip64_fields.push(offset);
        }
        if !zip64_fields.is_empty() {
            write_u16(&mut central_extra, 0x0001);
            write_u16(
                &mut central_extra,
                u16::try_from(zip64_fields.len() * 8).context("archive extra field too long")?,
            );
            for field in &zip64_fields {
                write_u64(&mut central_extra, *field);
            }
        }
        let central_extra_len =
            u16::try_from(central_extra.len()).context("archive extra field too long")?;
        let unix_mode = if entry.symlink {
            UNIX_SYMLINK_TYPE | 0o777
        } else {
            0o100000 | (entry.mode.unwrap_or(0o600) & 0o7777)
        };

        // Central directory header.
        write_u32(&mut central, 0x0201_4b50);
        write_u16(&mut central, (3u16 << 8) | version_needed); // made by Unix
        write_u16(&mut central, version_needed);
        write_u16(&mut central, 0x0800);
        write_u16(&mut central, method);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0x0021);
        write_u32(&mut central, crc);
        write_u32(
            &mut central,
            if sizes_zip64 {
                u32::MAX
            } else {
                compressed_size as u32
            },
        );
        write_u32(
            &mut central,
            if sizes_zip64 {
                u32::MAX
            } else {
                uncompressed_size as u32
            },
        );
        write_u16(&mut central, name_len);
        write_u16(&mut central, central_extra_len);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0);
        write_u16(&mut central, 0);
        write_u32(&mut central, unix_mode << 16);
        write_u32(
            &mut central,
            if offset_zip64 {
                u32::MAX
            } else {
                offset as u32
            },
        );
        central.extend_from_slice(name);
        central.extend_from_slice(&central_extra);
    }
    let central_offset = output.len() as u64;
    let central_size = central.len() as u64;
    output.extend_from_slice(&central);
    let need_zip64 = entries.len() >= u16::MAX as usize
        || central_size > u32::MAX as u64
        || central_offset > u32::MAX as u64;
    if need_zip64 {
        let eocd64_offset = output.len() as u64;
        write_u32(&mut output, ZIP64_EOCD_SIG);
        write_u64(&mut output, 44); // size of remaining record
        write_u16(&mut output, (3u16 << 8) | 45);
        write_u16(&mut output, 45);
        write_u32(&mut output, 0);
        write_u32(&mut output, 0);
        write_u64(&mut output, entries.len() as u64);
        write_u64(&mut output, entries.len() as u64);
        write_u64(&mut output, central_size);
        write_u64(&mut output, central_offset);
        write_u32(&mut output, ZIP64_LOCATOR_SIG);
        write_u32(&mut output, 0);
        write_u64(&mut output, eocd64_offset);
        write_u32(&mut output, 1);
    }
    write_u32(&mut output, 0x0605_4b50);
    write_u16(&mut output, 0);
    write_u16(&mut output, 0);
    let count16 = if entries.len() >= u16::MAX as usize {
        u16::MAX
    } else {
        entries.len() as u16
    };
    write_u16(&mut output, count16);
    write_u16(&mut output, count16);
    write_u32(
        &mut output,
        if central_size > u32::MAX as u64 {
            u32::MAX
        } else {
            central_size as u32
        },
    );
    write_u32(
        &mut output,
        if central_offset > u32::MAX as u64 {
            u32::MAX
        } else {
            central_offset as u32
        },
    );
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

/// Decode a ZIP archive with the default member-count and member-size bounds.
pub fn decode_zip_entries(data: &[u8]) -> Result<BTreeMap<String, ZipMember>> {
    decode_zip_entries_with_limits(data, MAX_ARCHIVE_ENTRIES, MAX_MEMBER_BYTES)
}

/// Decode a ZIP archive with explicit member-count and per-member uncompressed bounds.
pub fn decode_zip_entries_with_limits(
    data: &[u8],
    max_entries: usize,
    max_member_bytes: u64,
) -> Result<BTreeMap<String, ZipMember>> {
    let eocd =
        find_eocd(data).context("not a valid zip archive: missing end of central directory")?;
    if eocd + 22 > data.len() {
        bail!("truncated zip archive");
    }
    let comment_len = read_u16(data, eocd + 20).context("truncated zip archive")? as usize;
    if eocd + 22 + comment_len > data.len() {
        bail!("truncated zip archive comment");
    }
    let disk = read_u16(data, eocd + 4).context("truncated zip archive")?;
    let central_disk = read_u16(data, eocd + 6).context("truncated zip archive")?;
    if disk != 0 || central_disk != 0 {
        bail!("multi-disk zip archives are not supported");
    }
    let mut total = read_u16(data, eocd + 10).context("truncated zip archive")? as u64;
    let mut central_size = read_u32(data, eocd + 12).context("truncated zip archive")? as u64;
    let mut central_offset = read_u32(data, eocd + 16).context("truncated zip archive")? as u64;
    let needs_zip64 = total == u16::MAX as u64
        || central_size == u32::MAX as u64
        || central_offset == u32::MAX as u64;
    let locator_present = eocd >= 20 && read_u32(data, eocd - 20) == Some(ZIP64_LOCATOR_SIG);
    let mut central_limit = eocd;
    if needs_zip64 || locator_present {
        if !locator_present {
            bail!("ZIP64 archive is missing its end-of-central-directory locator");
        }
        let locator = eocd - 20;
        if read_u32(data, locator) != Some(ZIP64_LOCATOR_SIG) {
            bail!("ZIP64 locator is corrupt");
        }
        if read_u32(data, locator + 4) != Some(0) {
            bail!("multi-disk zip archives are not supported");
        }
        let eocd64_offset =
            usize::try_from(read_u64(data, locator + 8).context("truncated zip64 locator")?)
                .context("zip64 central directory offset is too large")?;
        if read_u32(data, locator + 16) != Some(1) {
            bail!("multi-disk zip archives are not supported");
        }
        if eocd64_offset
            .checked_add(56)
            .is_none_or(|end| end > data.len())
        {
            bail!("ZIP64 central directory is out of bounds");
        }
        if read_u32(data, eocd64_offset) != Some(ZIP64_EOCD_SIG) {
            bail!("ZIP64 end of central directory is corrupt");
        }
        let record_size = read_u64(data, eocd64_offset + 4).context("truncated zip64 record")?;
        if record_size < 44 {
            bail!("ZIP64 end of central directory record is too short");
        }
        let record_end = u64::try_from(eocd64_offset)
            .ok()
            .and_then(|offset| offset.checked_add(12))
            .and_then(|offset| offset.checked_add(record_size))
            .context("ZIP64 end of central directory size overflow")?;
        if record_end > data.len() as u64 {
            bail!("ZIP64 end of central directory is out of bounds");
        }
        let zip64_disk = read_u32(data, eocd64_offset + 16).context("truncated zip64 record")?;
        let zip64_central_disk =
            read_u32(data, eocd64_offset + 20).context("truncated zip64 record")?;
        if zip64_disk != 0 || zip64_central_disk != 0 {
            bail!("multi-disk zip archives are not supported");
        }
        total = read_u64(data, eocd64_offset + 32).context("truncated zip64 record")?;
        central_size = read_u64(data, eocd64_offset + 40).context("truncated zip64 record")?;
        central_offset = read_u64(data, eocd64_offset + 48).context("truncated zip64 record")?;
        central_limit = eocd64_offset;
    }
    if total > max_entries as u64 {
        bail!("zip archive has too many members ({total}; limit {max_entries})");
    }
    let total = usize::try_from(total).context("zip member count is too large")?;
    let central_size =
        usize::try_from(central_size).context("zip central directory is too large")?;
    let central_offset =
        usize::try_from(central_offset).context("zip central directory offset is too large")?;
    let central_end = central_offset
        .checked_add(central_size)
        .context("zip central directory offset overflow")?;
    if central_end > data.len() || central_end > central_limit {
        bail!("zip central directory is out of bounds");
    }
    let mut entries = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut cursor = central_offset;
    let mut total_expanded = 0u64;
    for _ in 0..total {
        if cursor.checked_add(46).is_none_or(|end| end > central_end) {
            bail!("zip central directory entry is corrupt");
        }
        if read_u32(data, cursor) != Some(0x0201_4b50) {
            bail!("zip central directory entry is corrupt");
        }
        let version_made_by = read_u16(data, cursor + 4).context("truncated zip entry")?;
        let flags = read_u16(data, cursor + 8).context("truncated zip entry")?;
        if flags & 1 != 0 {
            bail!("encrypted zip entries are not supported");
        }
        let method = read_u16(data, cursor + 10).context("truncated zip entry")?;
        let crc = read_u32(data, cursor + 16).context("truncated zip entry")?;
        let compressed_size32 = read_u32(data, cursor + 20).context("truncated zip entry")? as u64;
        let uncompressed_size32 =
            read_u32(data, cursor + 24).context("truncated zip entry")? as u64;
        let name_len = read_u16(data, cursor + 28).context("truncated zip entry")? as usize;
        let extra_len = read_u16(data, cursor + 30).context("truncated zip entry")? as usize;
        let comment_len = read_u16(data, cursor + 32).context("truncated zip entry")? as usize;
        let disk_start32 = read_u16(data, cursor + 34).context("truncated zip entry")?;
        let external_attrs = read_u32(data, cursor + 38).context("truncated zip entry")?;
        let local_offset32 = read_u32(data, cursor + 42).context("truncated zip entry")? as u64;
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
        let extra_end = name_end
            .checked_add(extra_len)
            .context("zip central directory overflow")?;
        let next = extra_end
            .checked_add(comment_len)
            .context("zip central directory overflow")?;
        if next > central_end {
            bail!("zip central directory entry overruns the directory");
        }

        let mut uncompressed_size = uncompressed_size32;
        let mut compressed_size = compressed_size32;
        let mut local_offset = local_offset32;
        let mut disk_start = disk_start32;
        let mut zip64_uncompressed_seen = false;
        let mut zip64_compressed_seen = false;
        let mut zip64_offset_seen = false;
        let mut zip64_disk_seen = false;
        let needs_local_size =
            uncompressed_size32 == u32::MAX as u64 || compressed_size32 == u32::MAX as u64;
        let needs_local_offset = local_offset32 == u32::MAX as u64;
        let needs_disk_start = disk_start32 == u16::MAX;
        let needs_zip64 = needs_local_size || needs_local_offset || needs_disk_start;
        let mut extra_cursor = name_end;
        while extra_cursor + 4 <= extra_end {
            let field_id = read_u16(data, extra_cursor).context("truncated zip extra field")?;
            let field_len =
                read_u16(data, extra_cursor + 2).context("truncated zip extra field")? as usize;
            let field_start = extra_cursor + 4;
            let field_end = field_start
                .checked_add(field_len)
                .context("zip extra field overflow")?;
            if field_end > extra_end {
                bail!("zip extra field overruns the member header");
            }
            if field_id == 0x0001 {
                let mut value_cursor = field_start;
                if uncompressed_size32 == u32::MAX as u64 {
                    uncompressed_size = read_u64(data, value_cursor)
                        .context("truncated ZIP64 uncompressed size")?;
                    zip64_uncompressed_seen = true;
                    value_cursor += 8;
                }
                if compressed_size32 == u32::MAX as u64 {
                    compressed_size =
                        read_u64(data, value_cursor).context("truncated ZIP64 compressed size")?;
                    zip64_compressed_seen = true;
                    value_cursor += 8;
                }
                if local_offset32 == u32::MAX as u64 {
                    local_offset =
                        read_u64(data, value_cursor).context("truncated ZIP64 local offset")?;
                    zip64_offset_seen = true;
                    value_cursor += 8;
                }
                if disk_start32 == u16::MAX {
                    let disk =
                        read_u32(data, value_cursor).context("truncated ZIP64 disk start")?;
                    disk_start = u16::try_from(disk).context("ZIP64 disk start is out of range")?;
                    zip64_disk_seen = true;
                    value_cursor += 4;
                }
                if value_cursor > field_end {
                    bail!("truncated ZIP64 extra field for {name}");
                }
            }
            extra_cursor = field_end;
        }
        if needs_zip64
            && ((uncompressed_size32 == u32::MAX as u64 && !zip64_uncompressed_seen)
                || (compressed_size32 == u32::MAX as u64 && !zip64_compressed_seen)
                || (local_offset32 == u32::MAX as u64 && !zip64_offset_seen)
                || (disk_start32 == u16::MAX && !zip64_disk_seen))
        {
            bail!("ZIP64 member {name} is missing its extra field");
        }
        if disk_start != 0 {
            bail!("multi-disk zip archives are not supported");
        }
        cursor = next;
        if !seen.insert(name.clone()) {
            bail!("duplicate zip member: {name}");
        }
        if uncompressed_size > max_member_bytes {
            bail!(
                "zip member {name} exceeds the uncompressed size limit ({uncompressed_size} > {max_member_bytes})"
            );
        }
        let local_offset =
            usize::try_from(local_offset).context("zip local offset is too large")?;
        if local_offset
            .checked_add(30)
            .is_none_or(|end| end > central_offset)
        {
            bail!("zip local header for {name} is out of bounds");
        }
        if read_u32(data, local_offset) != Some(0x0403_4b50) {
            bail!("zip local header for {name} is corrupt");
        }
        let local_flags = read_u16(data, local_offset + 6).context("truncated zip local header")?;
        if local_flags & 1 != 0 {
            bail!("encrypted zip entries are not supported");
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
        let payload_end = usize::try_from(compressed_size)
            .ok()
            .and_then(|size| payload_start.checked_add(size))
            .context("zip payload size overflow")?;
        if payload_end > central_offset {
            bail!("zip payload for {name} overruns the archive data area");
        }
        let payload = data
            .get(payload_start..payload_end)
            .context("truncated zip member payload")?;
        let decoded = match method {
            0 => {
                if payload.len() as u64 != uncompressed_size {
                    bail!("zip member {name} size mismatch");
                }
                payload.to_vec()
            }
            8 => {
                let limit = usize::try_from(uncompressed_size)
                    .context("zip member is too large for this platform")?;
                let mut decoder = DeflateDecoder::new(payload);
                let mut output = Vec::with_capacity(limit.min(64 * 1024 * 1024));
                decoder
                    .by_ref()
                    .take(uncompressed_size.saturating_add(1))
                    .read_to_end(&mut output)
                    .with_context(|| format!("zip member {name} failed to decompress"))?;
                if output.len() as u64 != uncompressed_size {
                    bail!("zip member {name} size mismatch");
                }
                output
            }
            _ => bail!("unsupported zip compression method {method} for {name}"),
        };
        if decoded.len() as u64 != uncompressed_size {
            bail!("zip member {name} size mismatch");
        }
        if crc32(&decoded) != crc {
            bail!("zip member {name} failed CRC-32 check");
        }
        total_expanded = total_expanded
            .checked_add(uncompressed_size)
            .context("zip expanded size overflow")?;
        if total_expanded > MAX_TOTAL_EXPANDED_BYTES {
            bail!("zip archive expands beyond the supported size limit");
        }
        if name.ends_with('/') {
            continue;
        }
        let unix_host = (version_made_by >> 8) == 3;
        let unix_mode = if unix_host {
            Some((external_attrs >> 16) & 0xFFFF)
        } else {
            None
        };
        let symlink =
            unix_mode.is_some_and(|mode| (mode & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK_TYPE);
        entries.insert(
            name,
            ZipMember {
                data: decoded,
                mode: unix_mode.map(|mode| mode & 0o7777),
                symlink,
            },
        );
    }
    Ok(entries)
}

/// Decode a ZIP archive, validating headers, sizes and CRC-32 for every member.
pub fn decode_zip(data: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    Ok(decode_zip_entries(data)?
        .into_iter()
        .map(|(name, member)| (name, member.data))
        .collect())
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

/// Remove the SQLite sidecar files beside `target` (never the main database).
pub fn remove_sqlite_sidecars(target: &Path) -> Result<()> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .context("SQLite target has no file name")?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = target.with_file_name(format!("{name}{suffix}"));
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("remove SQLite sidecar {}", sidecar.display()));
            }
        }
    }
    Ok(())
}

/// Restore a validated SQLite database file over `target` through SQLite's backup API.
///
/// Keeps the destination inode and WAL state coherent for any live reader/writer, then
/// checkpoints the restored pages. If SQLite cannot open/backup the destination (for example a
/// corrupt main file), falls back to removing the destination's stale sidecars and atomically
/// replacing the file. The restored copy is always integrity-checked before returning.
pub fn restore_sqlite_file(source: &Path, target: &Path, mode: Option<u32>) -> Result<()> {
    verify_sqlite_file(source)
        .with_context(|| format!("verify SQLite restore source {}", source.display()))?;
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let backup_result = (|| -> Result<()> {
        let source_conn = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open restore source {}", source.display()))?;
        let mut target_conn = Connection::open(target)
            .with_context(|| format!("open restore target {}", target.display()))?;
        let _ = target_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        {
            let backup = rusqlite::backup::Backup::new(&source_conn, &mut target_conn)
                .context("start SQLite backup")?;
            backup
                .run_to_completion(256, Duration::from_millis(0), None)
                .context("copy SQLite pages")?;
        }
        let _ = target_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        drop(target_conn);
        drop(source_conn);
        Ok(())
    })();
    if let Err(error) = backup_result {
        let bytes = fs::read(source)
            .with_context(|| format!("read SQLite restore source {}", source.display()))?;
        remove_sqlite_sidecars(target)?;
        atomic_write(target, &bytes, mode).with_context(|| {
            format!(
                "replace SQLite target {} after backup API failure: {error:#}",
                target.display()
            )
        })?;
    }
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(target, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = mode;
    verify_sqlite_file(target)
        .with_context(|| format!("verify restored SQLite database {}", target.display()))?;
    Ok(())
}

/// Restore archived SQLite bytes into `target`, validating the staged copy first.
pub fn restore_sqlite_bytes(target: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let mut staged = tempfile::Builder::new()
        .prefix(".hermes-restore.")
        .suffix(".db")
        .tempfile_in(parent)
        .with_context(|| format!("stage SQLite restore for {}", target.display()))?;
    staged
        .write_all(bytes)
        .context("write staged SQLite restore")?;
    staged.as_file().sync_all()?;
    verify_sqlite_file(staged.path()).context("verify archived SQLite database")?;
    restore_sqlite_file(staged.path(), target, mode)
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
            ArchiveEntry::file("a.txt", b"hello".to_vec()),
            ArchiveEntry::file("dir/b.bin", vec![0u8, 1, 2, 3, 4]),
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

    #[test]
    fn zip64_entry_counts_and_member_metadata_round_trip() {
        let entries: Vec<ArchiveEntry> = (0..65_535)
            .map(|index| ArchiveEntry::file(format!("f{index:05}"), Vec::new()))
            .collect();
        let encoded = encode_zip(&entries).unwrap();
        let decoded = decode_zip_entries(&encoded).unwrap();
        assert_eq!(decoded.len(), 65_535);
        assert!(decoded.contains_key("f65534"));

        let metadata = vec![
            ArchiveEntry::file("bin/tool", b"#!/bin/sh\n".to_vec()).with_mode(Some(0o755)),
            ArchiveEntry {
                name: "skills/link".to_owned(),
                data: b"demo/SKILL.md".to_vec(),
                mode: Some(0o777),
                symlink: true,
            },
        ];
        let decoded = decode_zip_entries(&encode_zip(&metadata).unwrap()).unwrap();
        assert_eq!(decoded["bin/tool"].mode, Some(0o755));
        assert!(!decoded["bin/tool"].symlink);
        assert_eq!(decoded["skills/link"].mode, Some(0o777));
        assert!(decoded["skills/link"].symlink);
        assert_eq!(decoded["skills/link"].data, b"demo/SKILL.md");
    }

    #[test]
    fn member_bounds_reject_oversized_and_excess_members() {
        let entries = vec![
            ArchiveEntry::file("a.txt", b"123456".to_vec()),
            ArchiveEntry::file("b.txt", b"x".to_vec()),
        ];
        let encoded = encode_zip(&entries).unwrap();
        assert!(decode_zip_entries_with_limits(&encoded, 1, 16).is_err());
        assert!(decode_zip_entries_with_limits(&encoded, 10, 4).is_err());
        assert_eq!(
            decode_zip_entries_with_limits(&encoded, 10, 6)
                .unwrap()
                .len(),
            2
        );
    }
}
