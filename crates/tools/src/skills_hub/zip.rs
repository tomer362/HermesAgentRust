//! Minimal ZIP reader for ClawHub skill archives (stored + deflated entries).

use std::io::Read;

use flate2::read::DeflateDecoder;

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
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

/// Extract regular files from a ZIP archive as `(name, bytes)` in central-directory order.
/// Refuses malformed archives, unsupported compression and oversized entries.
pub fn extract_entries(
    data: &[u8],
    max_entry_bytes: usize,
) -> Result<Vec<(String, Vec<u8>)>, String> {
    let eocd = find_eocd(data).ok_or_else(|| "missing end of central directory".to_owned())?;
    let total = read_u16(data, eocd + 10).ok_or_else(|| "bad zip".to_owned())? as usize;
    let offset = read_u32(data, eocd + 16).ok_or_else(|| "bad zip".to_owned())? as usize;
    let mut cursor = offset;
    let mut entries = Vec::new();
    for _ in 0..total {
        if read_u32(data, cursor) != Some(0x0201_4b50) {
            return Err("bad central directory".to_owned());
        }
        let method = read_u16(data, cursor + 10).ok_or_else(|| "bad zip".to_owned())?;
        let compressed_size =
            read_u32(data, cursor + 20).ok_or_else(|| "bad zip".to_owned())? as usize;
        let uncompressed_size =
            read_u32(data, cursor + 24).ok_or_else(|| "bad zip".to_owned())? as usize;
        let name_len = read_u16(data, cursor + 28).ok_or_else(|| "bad zip".to_owned())? as usize;
        let extra_len = read_u16(data, cursor + 30).ok_or_else(|| "bad zip".to_owned())? as usize;
        let comment_len = read_u16(data, cursor + 32).ok_or_else(|| "bad zip".to_owned())? as usize;
        let local_offset =
            read_u32(data, cursor + 42).ok_or_else(|| "bad zip".to_owned())? as usize;
        let name_start = cursor + 46;
        let name_end = name_start + name_len;
        let name = String::from_utf8_lossy(
            data.get(name_start..name_end)
                .ok_or_else(|| "bad zip".to_owned())?,
        )
        .into_owned();
        if read_u32(data, local_offset) != Some(0x0403_4b50) {
            return Err("bad local header".to_owned());
        }
        let local_name_len =
            read_u16(data, local_offset + 26).ok_or_else(|| "bad zip".to_owned())? as usize;
        let local_extra_len =
            read_u16(data, local_offset + 28).ok_or_else(|| "bad zip".to_owned())? as usize;
        let payload = local_offset + 30 + local_name_len + local_extra_len;
        cursor = name_end + extra_len + comment_len;
        if name.ends_with('/') || name.ends_with('\\') {
            continue;
        }
        if uncompressed_size > max_entry_bytes {
            continue;
        }
        let raw = match data.get(payload..payload + compressed_size) {
            Some(raw) => raw,
            None => continue,
        };
        let bytes = if compressed_size == 0 && uncompressed_size == 0 {
            Vec::new()
        } else {
            match method {
                0 => raw.to_vec(),
                8 => {
                    let mut decoded = Vec::with_capacity(uncompressed_size);
                    if DeflateDecoder::new(raw).read_to_end(&mut decoded).is_err() {
                        continue;
                    }
                    decoded
                }
                _ => continue,
            }
        };
        entries.push((name, bytes));
    }
    Ok(entries)
}
