//! Pure-Rust legacy binary Office extraction from OLE Compound File packages:
//! Word `.doc` piece tables, Excel `.xls` BIFF8 strings, and PowerPoint
//! `.ppt`/`.pps`/`.pot` text atoms.

use super::{ExtractionError, extraction_error};

const CFB_MAGIC: &[u8; 8] = b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1";
const MAX_REGULAR_SECTOR: u32 = 0xffff_fffa;
const END_OF_CHAIN: u32 = 0xffff_fffe;
const FREE_SECT: u32 = 0xffff_ffff;
const MAX_OUTPUT_CHARS: usize = 8 * 1024 * 1024;

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        data.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn cp1252(byte: u8) -> char {
    match byte {
        0x80 => '\u{20ac}',
        0x82 => '\u{201a}',
        0x83 => '\u{0192}',
        0x84 => '\u{201e}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02c6}',
        0x89 => '\u{2030}',
        0x8a => '\u{0160}',
        0x8b => '\u{2039}',
        0x8c => '\u{0152}',
        0x8e => '\u{017d}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201c}',
        0x94 => '\u{201d}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02dc}',
        0x99 => '\u{2122}',
        0x9a => '\u{0161}',
        0x9b => '\u{203a}',
        0x9c => '\u{0153}',
        0x9e => '\u{017e}',
        0x9f => '\u{0178}',
        other => char::from(other),
    }
}

fn utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    char::decode_utf16(units)
        .map(|character| character.unwrap_or('\u{fffd}'))
        .collect()
}

struct DirEntry {
    name: String,
    kind: u8,
    start: u32,
    size: u64,
}

struct CompoundFile<'a> {
    data: &'a [u8],
    sector_size: usize,
    mini_sector_size: usize,
    mini_cutoff: usize,
    fat: Vec<u32>,
    mini_fat: Vec<u32>,
    entries: Vec<DirEntry>,
}

impl<'a> CompoundFile<'a> {
    fn open(data: &'a [u8]) -> Result<Self, ExtractionError> {
        if data.len() < 512 || data.get(..8) != Some(CFB_MAGIC.as_slice()) {
            return Err(extraction_error(
                "Not a valid OLE Office document: missing compound-file header",
            ));
        }
        let sector_shift = u16_at(data, 0x1e).unwrap_or(9) as u32;
        let mini_shift = u16_at(data, 0x20).unwrap_or(6) as u32;
        if !(9..=12).contains(&sector_shift) || !(6..=9).contains(&mini_shift) {
            return Err(extraction_error(
                "Not a valid OLE Office document: unsupported sector size",
            ));
        }
        let sector_size = 1usize << sector_shift;
        let mini_sector_size = 1usize << mini_shift;
        let num_fat_sectors = u32_at(data, 0x2c).unwrap_or(0) as usize;
        let first_dir_sector = u32_at(data, 0x30).unwrap_or(END_OF_CHAIN);
        let mini_cutoff = u32_at(data, 0x38).unwrap_or(4096) as usize;
        let first_mini_fat = u32_at(data, 0x3c).unwrap_or(END_OF_CHAIN);
        let num_mini_fat = u32_at(data, 0x40).unwrap_or(0) as usize;
        let first_difat = u32_at(data, 0x44).unwrap_or(END_OF_CHAIN);
        let num_difat = u32_at(data, 0x48).unwrap_or(0) as usize;

        let mut fat_sectors = Vec::new();
        for index in 0..109 {
            let value = u32_at(data, 0x4c + index * 4).unwrap_or(FREE_SECT);
            if value < MAX_REGULAR_SECTOR && fat_sectors.len() < num_fat_sectors.max(1) {
                fat_sectors.push(value);
            }
        }
        let mut difat_sector = first_difat;
        let mut difat_guard = 0usize;
        while difat_sector < MAX_REGULAR_SECTOR
            && difat_guard < num_difat.min(4096)
            && fat_sectors.len() < num_fat_sectors.max(1)
        {
            difat_guard += 1;
            let Some(sector) = Self::sector_slice(data, sector_size, difat_sector) else {
                break;
            };
            let entries_per_sector = sector_size / 4;
            if entries_per_sector < 2 {
                break;
            }
            for index in 0..entries_per_sector - 1 {
                let value = u32_at(sector, index * 4).unwrap_or(FREE_SECT);
                if value < MAX_REGULAR_SECTOR {
                    fat_sectors.push(value);
                }
            }
            difat_sector = u32_at(sector, (entries_per_sector - 1) * 4).unwrap_or(END_OF_CHAIN);
        }

        let mut fat = Vec::new();
        for sector_id in fat_sectors.into_iter().take(num_fat_sectors.max(1)) {
            let Some(sector) = Self::sector_slice(data, sector_size, sector_id) else {
                continue;
            };
            for chunk in sector.chunks_exact(4) {
                fat.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
        if fat.is_empty() {
            return Err(extraction_error(
                "Not a valid OLE Office document: missing FAT",
            ));
        }

        let directory_chain = Self::chain(&fat, first_dir_sector, data.len() / sector_size + 2);
        let mut entries = Vec::new();
        for sector_id in directory_chain {
            let Some(sector) = Self::sector_slice(data, sector_size, sector_id) else {
                break;
            };
            for chunk in sector.chunks_exact(128) {
                let kind = chunk[0x42];
                if kind == 0 {
                    continue;
                }
                let name_len = u16_at(chunk, 0x40).unwrap_or(0) as usize;
                let name_bytes = name_len.saturating_sub(2).min(64);
                let name = utf16le(chunk.get(..name_bytes).unwrap_or(&[]));
                let start = u32_at(chunk, 0x74).unwrap_or(END_OF_CHAIN);
                let size = u64_at(chunk, 0x78).unwrap_or(0);
                entries.push(DirEntry {
                    name,
                    kind,
                    start,
                    size,
                });
            }
        }
        if entries.is_empty() {
            return Err(extraction_error(
                "Not a valid OLE Office document: empty directory",
            ));
        }

        let mut mini_fat = Vec::new();
        if first_mini_fat < MAX_REGULAR_SECTOR && num_mini_fat > 0 {
            for sector_id in Self::chain(&fat, first_mini_fat, data.len() / sector_size + 2) {
                let Some(sector) = Self::sector_slice(data, sector_size, sector_id) else {
                    break;
                };
                for chunk in sector.chunks_exact(4) {
                    mini_fat.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }

        Ok(Self {
            data,
            sector_size,
            mini_sector_size,
            mini_cutoff,
            fat,
            mini_fat,
            entries,
        })
    }

    fn sector_slice<'b>(data: &'b [u8], sector_size: usize, sector_id: u32) -> Option<&'b [u8]> {
        let offset = (sector_id as usize)
            .checked_add(1)?
            .checked_mul(sector_size)?;
        data.get(offset..offset.checked_add(sector_size)?)
    }

    fn chain(fat: &[u32], start: u32, max_steps: usize) -> Vec<u32> {
        let mut out = Vec::new();
        let mut current = start;
        let mut seen = std::collections::BTreeSet::new();
        while current < MAX_REGULAR_SECTOR && out.len() < max_steps && seen.insert(current) {
            out.push(current);
            let Some(&next) = fat.get(current as usize) else {
                break;
            };
            if next == END_OF_CHAIN || next == FREE_SECT {
                break;
            }
            current = next;
        }
        out
    }

    fn read_regular(&self, start: u32, size: u64) -> Result<Vec<u8>, ExtractionError> {
        let max = super::MAX_DOCUMENT_BYTES;
        let size = usize::try_from(size).unwrap_or(max);
        if size > max {
            return Err(extraction_error(format!(
                "Document too large to convert ({} bytes, limit is {})",
                size, max
            )));
        }
        let mut out = Vec::with_capacity(size.min(self.data.len()));
        for sector_id in Self::chain(&self.fat, start, self.data.len() / self.sector_size + 2) {
            let Some(sector) = Self::sector_slice(self.data, self.sector_size, sector_id) else {
                break;
            };
            out.extend_from_slice(sector);
            if out.len() >= size {
                break;
            }
        }
        out.truncate(size);
        Ok(out)
    }

    fn read_stream(&self, name: &str) -> Result<Option<Vec<u8>>, ExtractionError> {
        let Some(entry) = self
            .entries
            .iter()
            .find(|entry| entry.kind == 2 && entry.name.eq_ignore_ascii_case(name))
        else {
            return Ok(None);
        };
        let size = usize::try_from(entry.size).unwrap_or(usize::MAX);
        let data = if size < self.mini_cutoff && size > 0 {
            let Some(root) = self.entries.iter().find(|entry| entry.kind == 5) else {
                return Ok(None);
            };
            let mini_stream = self.read_regular(root.start, root.size)?;
            let mut out = Vec::with_capacity(size.min(mini_stream.len()));
            let mut current = entry.start;
            let mut seen = std::collections::BTreeSet::new();
            while current < MAX_REGULAR_SECTOR
                && out.len() < size
                && seen.insert(current)
                && out.len() < mini_stream.len() + self.mini_sector_size
            {
                let offset = current as usize * self.mini_sector_size;
                let Some(slice) =
                    mini_stream.get(offset..offset.saturating_add(self.mini_sector_size))
                else {
                    break;
                };
                out.extend_from_slice(slice);
                let Some(&next) = self.mini_fat.get(current as usize) else {
                    break;
                };
                if next == END_OF_CHAIN || next == FREE_SECT {
                    break;
                }
                current = next;
            }
            out.truncate(size);
            out
        } else {
            self.read_regular(entry.start, entry.size)?
        };
        Ok(Some(data))
    }
}

fn normalize_office_text(text: &str) -> String {
    let mut out = String::new();
    let mut chars = 0usize;
    for character in text.chars() {
        if chars >= MAX_OUTPUT_CHARS {
            out.push_str("\n… [extraction truncated at the bounded output limit]");
            break;
        }
        let mapped = match character {
            '\r' | '\u{000b}' | '\u{000c}' | '\u{000e}' => '\n',
            '\u{0007}' => '\t',
            '\0' => continue,
            c if c.is_control() && c != '\n' && c != '\t' => continue,
            c => c,
        };
        out.push(mapped);
        chars += 1;
    }
    let mut lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    let mut result = lines.join("\n");
    result.push('\n');
    result
}

fn extract_doc(data: &[u8]) -> Result<String, ExtractionError> {
    let compound = CompoundFile::open(data)?;
    let word = compound
        .read_stream("WordDocument")?
        .ok_or_else(|| extraction_error("Not a valid DOC: missing WordDocument stream"))?;
    if word.len() < 0x20 {
        return Err(extraction_error("Not a valid DOC: truncated FIB"));
    }
    let ident = u16_at(&word, 0).unwrap_or(0);
    if ident != 0xa5ec && ident != 0xa5dc {
        return Err(extraction_error(
            "Not a valid DOC: unrecognized Word file identifier",
        ));
    }
    if ident == 0xa5dc {
        return Err(extraction_error(
            "DOC is an older Word 6/95 binary document; convert it with libreoffice --headless --convert-to txt",
        ));
    }
    let flags = u16_at(&word, 0x0a).unwrap_or(0);
    let table_name = if flags & 0x0200 != 0 {
        "1Table"
    } else {
        "0Table"
    };
    let table = compound
        .read_stream(table_name)?
        .or(compound.read_stream("1Table")?)
        .or(compound.read_stream("0Table")?)
        .ok_or_else(|| extraction_error("Not a valid DOC: missing table stream"))?;
    let csw = u16_at(&word, 0x20).unwrap_or(0) as usize;
    let after_rgw = 0x22usize
        .checked_add(csw.checked_mul(2).unwrap_or(0))
        .ok_or_else(|| extraction_error("Not a valid DOC: malformed FIB"))?;
    let cslw = u16_at(&word, after_rgw).unwrap_or(0) as usize;
    let after_rglw = after_rgw
        .checked_add(2)
        .and_then(|value| value.checked_add(cslw.checked_mul(4)?))
        .ok_or_else(|| extraction_error("Not a valid DOC: malformed FIB"))?;
    let _cb_rg_fc_lcb = u16_at(&word, after_rglw).unwrap_or(0);
    let pairs = after_rglw
        .checked_add(2)
        .ok_or_else(|| extraction_error("Not a valid DOC: malformed FIB"))?;
    let clx_offset = pairs
        .checked_add(33 * 8)
        .ok_or_else(|| extraction_error("Not a valid DOC: malformed FIB"))?;
    let fc_clx = u32_at(&word, clx_offset).unwrap_or(0) as usize;
    let lcb_clx = u32_at(&word, clx_offset + 4).unwrap_or(0) as usize;
    if lcb_clx == 0 {
        return Err(extraction_error("DOC contains no text piece table"));
    }
    let clx = table
        .get(fc_clx..fc_clx.saturating_add(lcb_clx))
        .ok_or_else(|| extraction_error("Not a valid DOC: piece table out of range"))?;
    let mut position = 0usize;
    let mut text = String::new();
    while position < clx.len() {
        match clx[position] {
            0x01 => {
                let Some(length) = u16_at(clx, position + 1) else {
                    break;
                };
                position = position.saturating_add(3 + length as usize).min(clx.len());
            }
            0x02 => {
                let Some(plc_len) = u32_at(clx, position + 1).map(|v| v as usize) else {
                    break;
                };
                let start = position + 5;
                let end = start.saturating_add(plc_len).min(clx.len());
                let plc = &clx[start..end];
                if plc.len() < 16 {
                    break;
                }
                let Some(count) = plc_len.checked_sub(4).and_then(|value| {
                    if value % 12 == 0 {
                        Some(value / 12)
                    } else {
                        None
                    }
                }) else {
                    break;
                };
                let mut cps = Vec::with_capacity(count + 1);
                for index in 0..=count {
                    cps.push(u32_at(plc, index * 4).unwrap_or(0) as usize);
                }
                let pcd_start = (count + 1) * 4;
                for index in 0..count {
                    let Some(pcd) = plc.get(pcd_start + index * 8..pcd_start + index * 8 + 8)
                    else {
                        break;
                    };
                    let fc_raw = u32_at(pcd, 2).unwrap_or(0);
                    let compressed = fc_raw & 0x4000_0000 != 0;
                    let fc = (fc_raw & 0x3fff_ffff) as usize;
                    let char_count = cps
                        .get(index + 1)
                        .copied()
                        .unwrap_or(0)
                        .saturating_sub(cps.get(index).copied().unwrap_or(0));
                    if compressed {
                        let offset = fc / 2;
                        let Some(bytes) = word.get(offset..offset.saturating_add(char_count))
                        else {
                            continue;
                        };
                        text.extend(bytes.iter().map(|byte| cp1252(*byte)));
                    } else {
                        let Some(bytes) =
                            word.get(fc..fc.saturating_add(char_count.saturating_mul(2)))
                        else {
                            continue;
                        };
                        text.push_str(&utf16le(bytes));
                    }
                }
                break;
            }
            _ => position += 1,
        }
    }
    let normalized = normalize_office_text(&text);
    if normalized.trim().is_empty() {
        return Err(extraction_error("DOC contains no extractable text"));
    }
    Ok(normalized)
}

fn extract_ppt(data: &[u8]) -> Result<String, ExtractionError> {
    let compound = CompoundFile::open(data)?;
    let stream = compound
        .read_stream("PowerPoint Document")?
        .ok_or_else(|| extraction_error("Not a valid PPT: missing PowerPoint Document stream"))?;
    let mut text = String::new();
    parse_ppt_records(&stream, 0, stream.len(), 0, &mut text);
    let normalized = normalize_office_text(&text);
    if normalized.trim().is_empty() {
        return Err(extraction_error("PPT contains no extractable text"));
    }
    Ok(normalized)
}

fn parse_ppt_records(data: &[u8], start: usize, end: usize, depth: usize, out: &mut String) {
    if depth > 32 {
        return;
    }
    let mut position = start;
    while position + 8 <= end {
        let version_instance = u16_at(data, position).unwrap_or(0);
        let record_type = u16_at(data, position + 2).unwrap_or(0);
        let length = u32_at(data, position + 4).unwrap_or(0) as usize;
        let body_start = position + 8;
        let Some(body_end) = body_start.checked_add(length).filter(|value| *value <= end) else {
            break;
        };
        position = body_end;
        if version_instance & 0x000f == 0x000f {
            parse_ppt_records(data, body_start, body_end, depth + 1, out);
        } else if record_type == 0x0fa0 {
            let body = &data[body_start..body_end];
            text_push(out, &utf16le(body));
        } else if record_type == 0x0fa8 {
            let body = &data[body_start..body_end];
            let decoded: String = body.iter().map(|byte| cp1252(*byte)).collect();
            text_push(out, &decoded);
        }
    }
}

fn text_push(out: &mut String, text: &str) {
    if out.len() >= MAX_OUTPUT_CHARS {
        return;
    }
    if !out.is_empty() && !out.ends_with(['\n', ' ', '\t']) && !text.starts_with(['\n', ' ', '\t'])
    {
        out.push('\n');
    }
    out.push_str(text);
}

fn extract_xls(data: &[u8]) -> Result<String, ExtractionError> {
    let compound = CompoundFile::open(data)?;
    let stream = compound
        .read_stream("Workbook")?
        .or(compound.read_stream("Book")?)
        .ok_or_else(|| extraction_error("Not a valid XLS: missing Workbook stream"))?;
    let mut records = Vec::new();
    let mut position = 0usize;
    while position + 4 <= stream.len() {
        let id = u16_at(&stream, position).unwrap_or(0);
        let length = u16_at(&stream, position + 2).unwrap_or(0) as usize;
        let body_start = position + 4;
        let Some(body_end) = body_start
            .checked_add(length)
            .filter(|end| *end <= stream.len())
        else {
            break;
        };
        records.push((id, &stream[body_start..body_end]));
        position = body_end;
    }
    let mut strings = Vec::new();
    for (index, (id, body)) in records.iter().enumerate() {
        if *id == 0x00fc {
            let mut joined = body.to_vec();
            let mut next = index + 1;
            while next < records.len() && records[next].0 == 0x003c {
                joined.extend_from_slice(records[next].1);
                next += 1;
            }
            strings.extend(parse_sst(&joined));
        } else if *id == 0x0204 {
            if let Some(text) = parse_biff8_label(body) {
                strings.push(text);
            }
        } else if *id == 0x0203 {
            if let Some(value) = u64_at(body, 6).map(f64::from_bits) {
                strings.push(format_number(value));
            }
        }
    }
    let mut out = String::new();
    for value in strings {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    let normalized = normalize_office_text(&out);
    if normalized.trim().is_empty() {
        return Err(extraction_error("XLS contains no extractable text"));
    }
    Ok(normalized)
}

fn format_number(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else if value.is_finite() {
        format!("{value}")
    } else {
        String::new()
    }
}

fn parse_biff8_label(body: &[u8]) -> Option<String> {
    // BIFF8 LABEL: row(2), col(2), xf(2), cch(2), grbit(1), chars.
    let cch = u16_at(body, 6)? as usize;
    let flags = *body.get(8)?;
    let (bytes_start, wide) = (9usize, flags & 1 != 0);
    if wide {
        let bytes = body.get(bytes_start..bytes_start.checked_add(cch * 2)?)?;
        Some(utf16le(bytes))
    } else {
        let bytes = body.get(bytes_start..bytes_start.checked_add(cch)?)?;
        Some(bytes.iter().map(|byte| cp1252(*byte)).collect())
    }
}

fn parse_sst(body: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if body.len() < 8 {
        return out;
    }
    let unique = u32_at(body, 4).unwrap_or(0) as usize;
    let mut position = 8usize;
    for _ in 0..unique.min(100_000) {
        if position + 3 > body.len() {
            break;
        }
        let cch = u16_at(body, position).unwrap_or(0) as usize;
        let flags = body[position + 2];
        position += 3;
        let wide = flags & 0x01 != 0;
        let rich = flags & 0x08 != 0;
        let extended = flags & 0x04 != 0;
        let mut rich_runs = 0usize;
        if rich {
            let Some(count) = u16_at(body, position) else {
                break;
            };
            rich_runs = count as usize;
            position += 2;
        }
        let mut extended_bytes = 0usize;
        if extended {
            let Some(count) = u32_at(body, position) else {
                break;
            };
            extended_bytes = count as usize;
            position += 4;
        }
        let byte_count = if wide { cch.saturating_mul(2) } else { cch };
        let Some(end) = position
            .checked_add(byte_count)
            .filter(|end| *end <= body.len())
        else {
            break;
        };
        let text = if wide {
            utf16le(&body[position..end])
        } else {
            body[position..end]
                .iter()
                .map(|byte| cp1252(*byte))
                .collect()
        };
        position = end;
        let skip = rich_runs.saturating_mul(4).saturating_add(extended_bytes);
        position = position.saturating_add(skip).min(body.len());
        out.push(text);
    }
    out
}

pub(super) fn extract(data: &[u8], extension: &str) -> Result<String, ExtractionError> {
    match extension {
        ".doc" => extract_doc(data),
        ".xls" => extract_xls(data),
        ".ppt" | ".pps" | ".pot" => extract_ppt(data),
        _ => Err(extraction_error("Unsupported legacy Office document type")),
    }
}
