//! BIFF8 spreadsheet extraction for legacy Excel `.xls` workbooks:
//! bounded sheet/cell grid reconstruction with BIFF5-style flat-string
//! fallback for minimal files without worksheet records.

use std::collections::BTreeMap;

use super::super::{ExtractionError, extraction_error};
use super::{cp1252, u16_at, u32_at, u64_at, utf16le};

const MAX_RECORDS: usize = 1_000_000;
const MAX_SHEETS: usize = 200;
const MAX_ROWS_PER_SHEET: usize = 5_000;
const MAX_COLS_PER_SHEET: usize = 256;

pub(super) struct XlsExtraction {
    pub text: String,
    pub sheets: usize,
}

struct Sheet {
    name: String,
    visible: bool,
    cells: BTreeMap<(u32, u16), String>,
}

struct Record<'a> {
    id: u16,
    offset: usize,
    body: &'a [u8],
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

fn parse_short_string(body: &[u8]) -> String {
    let Some(cch) = u16_at(body, 0).map(|value| value as usize) else {
        return String::new();
    };
    let Some(flags) = body.get(2).copied() else {
        return String::new();
    };
    let wide = flags & 0x01 != 0;
    let start = 3usize;
    let byte_count = if wide { cch.saturating_mul(2) } else { cch };
    let Some(bytes) = body.get(start..start.saturating_add(byte_count)) else {
        return String::new();
    };
    if wide {
        utf16le(bytes)
    } else {
        bytes.iter().map(|byte| cp1252(*byte)).collect()
    }
}

fn parse_boundsheet(body: &[u8], biff8: bool) -> Option<(usize, bool, String)> {
    let offset = u32_at(body, 0)? as usize;
    let visible = body.get(4).is_some_and(|state| state & 0x03 == 0);
    let count = *body.get(6)? as usize;
    let (start, wide) = if biff8 {
        let flags = *body.get(7)?;
        (8usize, flags & 0x01 != 0)
    } else {
        (7usize, false)
    };
    let byte_count = if wide { count.saturating_mul(2) } else { count };
    let bytes = body.get(start..start.saturating_add(byte_count))?;
    let name = if wide {
        utf16le(bytes)
    } else {
        bytes.iter().map(|byte| cp1252(*byte)).collect()
    };
    Some((offset, visible, name))
}

fn decode_rk(raw: u32) -> Option<String> {
    let value = if raw & 0x02 != 0 {
        let signed = (raw as i32) >> 2;
        let mut value = f64::from(signed);
        if raw & 0x01 != 0 {
            value /= 100.0;
        }
        value
    } else {
        let bits = u64::from(raw & 0xffff_fffc) << 32;
        let mut value = f64::from_bits(bits);
        if raw & 0x01 != 0 {
            value /= 100.0;
        }
        value
    };
    Some(format_number(value))
}

fn parse_number(body: &[u8]) -> Option<String> {
    Some(format_number(f64::from_bits(u64_at(body, 6)?)))
}

fn set_cell(
    sheets: &mut [Sheet],
    sheet_index: Option<usize>,
    row: usize,
    col: usize,
    value: String,
) {
    let Some(sheet_index) = sheet_index else {
        return;
    };
    if value.trim().is_empty()
        || row >= MAX_ROWS_PER_SHEET
        || col >= MAX_COLS_PER_SHEET
        || sheet_index >= sheets.len()
    {
        return;
    }
    sheets[sheet_index]
        .cells
        .insert((row as u32, col as u16), value);
}

pub(super) fn extract(stream: &[u8]) -> Result<XlsExtraction, ExtractionError> {
    let mut records = Vec::new();
    let mut position = 0usize;
    while position + 4 <= stream.len() && records.len() < MAX_RECORDS {
        let id = u16_at(stream, position).unwrap_or(0);
        let length = u16_at(stream, position + 2).unwrap_or(0) as usize;
        let body_start = position + 4;
        let Some(body_end) = body_start
            .checked_add(length)
            .filter(|end| *end <= stream.len())
        else {
            break;
        };
        records.push(Record {
            id,
            offset: position,
            body: &stream[body_start..body_end],
        });
        position = body_end;
    }
    if records.is_empty() {
        return Err(extraction_error("XLS contains no BIFF records"));
    }

    let mut shared: Vec<String> = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if record.id == 0x00fc {
            let mut joined = record.body.to_vec();
            let mut next = index + 1;
            while next < records.len() && records[next].id == 0x003c {
                joined.extend_from_slice(records[next].body);
                next += 1;
            }
            shared.extend(parse_sst(&joined));
        }
    }

    let biff8 = records
        .iter()
        .find(|record| record.id == 0x0809)
        .and_then(|record| u16_at(record.body, 0))
        .is_none_or(|version| version >= 0x0600);
    let mut sheets: Vec<Sheet> = Vec::new();
    let mut offsets: BTreeMap<usize, usize> = BTreeMap::new();
    for record in &records {
        if record.id == 0x0085
            && sheets.len() < MAX_SHEETS
            && let Some((offset, visible, name)) = parse_boundsheet(record.body, biff8)
        {
            offsets.insert(offset, sheets.len());
            sheets.push(Sheet {
                name: if name.trim().is_empty() {
                    format!("Sheet{}", sheets.len() + 1)
                } else {
                    name
                },
                visible,
                cells: BTreeMap::new(),
            });
        }
    }

    let mut current_sheet: Option<usize> = None;
    let mut pending_formula: Option<(usize, usize, usize)> = None;
    for record in &records {
        if record.id == 0x0809 {
            current_sheet = offsets.get(&record.offset).copied();
            continue;
        }
        if record.id == 0x000a {
            current_sheet = None;
            continue;
        }
        if record.id == 0x0207 {
            if let Some((sheet, row, col)) = pending_formula.take() {
                let text = parse_short_string(record.body);
                set_cell(&mut sheets, Some(sheet), row, col, text);
            }
            continue;
        }
        let Some(sheet) = current_sheet else {
            continue;
        };
        match record.id {
            0x0204 => {
                // BIFF8 LABEL: row, col, xf, cch, grbit, chars.
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                if let Some(text) = parse_biff8_label(record.body) {
                    set_cell(&mut sheets, Some(sheet), row, col, text);
                }
            }
            0x00fd => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                let Some(index) = u32_at(record.body, 6).map(|value| value as usize) else {
                    continue;
                };
                if let Some(text) = shared.get(index) {
                    set_cell(&mut sheets, Some(sheet), row, col, text.clone());
                }
            }
            0x0203 => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                if let Some(value) = parse_number(record.body) {
                    set_cell(&mut sheets, Some(sheet), row, col, value);
                }
            }
            0x027e => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                if let Some(raw) = u32_at(record.body, 6)
                    && let Some(value) = decode_rk(raw)
                {
                    set_cell(&mut sheets, Some(sheet), row, col, value);
                }
            }
            0x00bd => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(first_col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                if record.body.len() < 12 {
                    continue;
                }
                let count = (record.body.len().saturating_sub(6)) / 6;
                for index in 0..count {
                    let Some(raw) = u32_at(record.body, 6 + index * 6) else {
                        break;
                    };
                    if let Some(value) = decode_rk(raw) {
                        set_cell(
                            &mut sheets,
                            Some(sheet),
                            row,
                            first_col.saturating_add(index),
                            value,
                        );
                    }
                }
            }
            0x0205 => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                let value = *record.body.get(6).unwrap_or(&0);
                let error = *record.body.get(7).unwrap_or(&0);
                let text = if error != 0 {
                    "#ERROR".to_owned()
                } else if value != 0 {
                    "TRUE".to_owned()
                } else {
                    "FALSE".to_owned()
                };
                set_cell(&mut sheets, Some(sheet), row, col, text);
            }
            0x0006 => {
                let Some(row) = u16_at(record.body, 0).map(usize::from) else {
                    continue;
                };
                let Some(col) = u16_at(record.body, 2).map(usize::from) else {
                    continue;
                };
                if record.body.len() >= 14 && record.body[12] == 0xff && record.body[13] == 0xff {
                    match record.body[6] {
                        0 => pending_formula = Some((sheet, row, col)),
                        1 => set_cell(
                            &mut sheets,
                            Some(sheet),
                            row,
                            col,
                            if record.body[8] != 0 {
                                "TRUE".to_owned()
                            } else {
                                "FALSE".to_owned()
                            },
                        ),
                        2 => set_cell(&mut sheets, Some(sheet), row, col, "#ERROR".to_owned()),
                        _ => {}
                    }
                } else if let Some(value) = parse_number(record.body) {
                    set_cell(&mut sheets, Some(sheet), row, col, value);
                }
            }
            _ => {}
        }
    }

    let has_sheet_cells = sheets
        .iter()
        .any(|sheet| sheet.visible && !sheet.cells.is_empty());
    if has_sheet_cells {
        let mut out = Vec::new();
        for sheet in &sheets {
            if !sheet.visible || sheet.cells.is_empty() {
                continue;
            }
            out.push(format!("# ── Sheet: {} ──", sheet.name));
            let max_row = sheet
                .cells
                .keys()
                .map(|(row, _)| *row as usize)
                .max()
                .unwrap_or(0);
            let max_col = sheet
                .cells
                .keys()
                .map(|(_, col)| *col as usize)
                .max()
                .unwrap_or(0);
            for row in 0..=max_row.min(MAX_ROWS_PER_SHEET - 1) {
                let mut cells = Vec::new();
                for col in 0..=max_col.min(MAX_COLS_PER_SHEET - 1) {
                    cells.push(
                        sheet
                            .cells
                            .get(&(row as u32, col as u16))
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
                while cells.last().is_some_and(|cell| cell.is_empty()) {
                    cells.pop();
                }
                if !cells.is_empty() {
                    out.push(cells.join("\t"));
                }
            }
            out.push(String::new());
        }
        let mut text = out.join("\n");
        if !text.ends_with('\n') {
            text.push('\n');
        }
        return Ok(XlsExtraction {
            text,
            sheets: sheets
                .iter()
                .filter(|sheet| sheet.visible && !sheet.cells.is_empty())
                .count(),
        });
    }
    if !sheets.is_empty() {
        return Err(extraction_error("XLS contains no extractable text"));
    }

    // Minimal/BIFF5 files without worksheet cell records keep the legacy
    // flat-string extraction order.
    let mut ordered = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if record.id == 0x00fc {
            let mut joined = record.body.to_vec();
            let mut next = index + 1;
            while next < records.len() && records[next].id == 0x003c {
                joined.extend_from_slice(records[next].body);
                next += 1;
            }
            ordered.extend(parse_sst(&joined));
        } else if record.id == 0x0204 {
            if let Some(text) = parse_biff8_label(record.body) {
                ordered.push(text);
            }
        } else if record.id == 0x0203 {
            if let Some(value) = parse_number(record.body) {
                ordered.push(value);
            }
        }
    }
    let mut out = String::new();
    for value in ordered {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    if out.trim().is_empty() {
        return Err(extraction_error("XLS contains no extractable text"));
    }
    out.push('\n');
    Ok(XlsExtraction {
        text: out,
        sheets: 0,
    })
}
