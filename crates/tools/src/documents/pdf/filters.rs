//! PDF stream filter primitives and predictors (PNG/TIFF) used by
//! `decode_stream`. All decoders are bounded by the caller's decoded-stream
//! limit and never allocate beyond it.

use std::io::Read;

use flate2::read::{DeflateDecoder, ZlibDecoder};

pub(super) fn ascii85_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    for &byte in data {
        if matches!(byte, b'\0' | b'\t' | b'\n' | b'\x0c' | b'\r' | b' ') {
            continue;
        }
        if byte == b'~' {
            break;
        }
        if byte == b'z' && count == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&byte) {
            continue;
        }
        group[count] = u32::from(byte - b'!');
        count += 1;
        if count == 5 {
            let mut value = 0u64;
            for digit in group {
                value = value * 85 + u64::from(digit);
            }
            out.extend_from_slice(&(value as u32).to_be_bytes());
            count = 0;
        }
    }
    if count > 0 {
        let original = count;
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let mut value = 0u64;
        for digit in group {
            value = value * 85 + u64::from(digit);
        }
        out.extend_from_slice(&(value as u32).to_be_bytes()[..original - 1]);
    }
    out
}

pub(super) fn run_length_decode(data: &[u8], limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < data.len() && out.len() < limit {
        let length = data[index];
        index += 1;
        if length == 128 {
            break;
        }
        if length < 128 {
            let count = (length as usize + 1).min(limit.saturating_sub(out.len()));
            let end = (index + count).min(data.len());
            out.extend_from_slice(&data[index..end]);
            index = (index + count).max(end);
        } else {
            let count = 257 - length as usize;
            let Some(&byte) = data.get(index) else {
                break;
            };
            index += 1;
            let count = count.min(limit.saturating_sub(out.len()));
            out.extend(std::iter::repeat_n(byte, count));
        }
    }
    out
}

pub(super) fn lzw_decode(data: &[u8], early_change: bool, limit: usize) -> Option<Vec<u8>> {
    const CLEAR: u16 = 256;
    const EOD: u16 = 257;
    let mut table: Vec<Vec<u8>> = (0..=255).map(|byte| vec![byte]).collect();
    table.resize(258, Vec::new());
    let mut code_size = 9usize;
    let mut bit_position = 0usize;
    let mut previous: Option<Vec<u8>> = None;
    let mut out = Vec::new();

    let mut read_code = |bits: usize| -> Option<u16> {
        if !(1..=12).contains(&bits) {
            return None;
        }
        let total_bits = data.len().checked_mul(8)?;
        if bit_position.checked_add(bits)? > total_bits {
            return None;
        }
        let mut value = 0u16;
        for _ in 0..bits {
            let byte = data[bit_position / 8];
            let bit = (byte >> (7 - (bit_position % 8))) & 1;
            value = (value << 1) | u16::from(bit);
            bit_position += 1;
        }
        Some(value)
    };

    loop {
        let code = read_code(code_size)?;
        if code == CLEAR {
            table.truncate(258);
            code_size = 9;
            previous = None;
            continue;
        }
        if code == EOD {
            break;
        }
        let entry = if (code as usize) < table.len() && !table[code as usize].is_empty() {
            table[code as usize].clone()
        } else if code as usize == table.len() {
            let previous = previous.as_ref()?;
            let mut entry = previous.clone();
            entry.push(previous[0]);
            entry
        } else {
            return None;
        };
        if out.len().saturating_add(entry.len()) > limit {
            out.extend_from_slice(&entry[..limit.saturating_sub(out.len())]);
            break;
        }
        out.extend_from_slice(&entry);
        if let Some(previous) = &previous
            && table.len() < 4096
        {
            let mut added = previous.clone();
            added.push(entry[0]);
            table.push(added);
        }
        previous = Some(entry);
        let threshold = (1usize << code_size) - usize::from(early_change && code_size > 9);
        if table.len() >= threshold && code_size < 12 {
            code_size += 1;
        }
    }
    Some(out)
}

fn read_flate(data: &[u8], limit: usize, zlib: bool) -> Option<Vec<u8>> {
    let mut decoded = Vec::new();
    if zlib {
        let mut decoder = ZlibDecoder::new(data);
        let mut limited = (&mut decoder).take(limit as u64 + 1);
        if limited.read_to_end(&mut decoded).is_err() && decoded.is_empty() {
            return None;
        }
    } else {
        let mut decoder = DeflateDecoder::new(data);
        let mut limited = (&mut decoder).take(limit as u64 + 1);
        if limited.read_to_end(&mut decoded).is_err() && decoded.is_empty() {
            return None;
        }
    }
    if decoded.len() > limit {
        decoded.truncate(limit);
    }
    Some(decoded)
}

pub(super) fn flate_decode(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    // Tolerant: try zlib framing first, then raw deflate for malformed files.
    if let Some(decoded) = read_flate(data, limit, true)
        && !decoded.is_empty()
    {
        return Some(decoded);
    }
    read_flate(data, limit, false)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PredictorConfig {
    pub predictor: usize,
    pub colors: usize,
    pub bits: usize,
    pub columns: usize,
    pub early_change: bool,
}

impl Default for PredictorConfig {
    fn default() -> Self {
        Self {
            predictor: 1,
            colors: 1,
            bits: 8,
            columns: 1,
            early_change: true,
        }
    }
}

fn paeth(left: u8, up: u8, up_left: u8) -> u8 {
    let estimate = i32::from(left) + i32::from(up) - i32::from(up_left);
    let left_distance = (estimate - i32::from(left)).abs();
    let up_distance = (estimate - i32::from(up)).abs();
    let diagonal_distance = (estimate - i32::from(up_left)).abs();
    if left_distance <= up_distance && left_distance <= diagonal_distance {
        left
    } else if up_distance <= diagonal_distance {
        up
    } else {
        up_left
    }
}

pub(super) fn apply_predictor(
    data: Vec<u8>,
    config: PredictorConfig,
    limit: usize,
) -> Option<Vec<u8>> {
    if config.predictor <= 1 {
        return Some(data);
    }
    let colors = config.colors.clamp(1, 64);
    let bits = match config.bits {
        1 | 2 | 4 | 8 | 16 => config.bits,
        _ => return Some(data),
    };
    let columns = config.columns.clamp(1, 1_000_000);
    let row_bits = columns.checked_mul(colors)?.checked_mul(bits)?;
    let row_bytes = row_bits.div_ceil(8);
    if row_bytes == 0 || row_bytes > limit {
        return None;
    }
    if config.predictor == 2 {
        return Some(tiff_predictor(data, row_bytes, colors, bits, limit));
    }
    if config.predictor >= 10 {
        let bytes_per_pixel = (colors.checked_mul(bits)?.div_ceil(8)).max(1);
        let mut out = Vec::with_capacity(data.len().min(limit));
        let mut previous = vec![0u8; row_bytes];
        let mut position = 0usize;
        while position < data.len() && out.len() < limit {
            let filter = data[position];
            position += 1;
            let available = (data.len() - position).min(row_bytes);
            let mut row = data[position..position + available].to_vec();
            row.resize(row_bytes, 0);
            position += available;
            match filter {
                0 => {}
                1 => {
                    for index in bytes_per_pixel..row_bytes {
                        row[index] = row[index].wrapping_add(row[index - bytes_per_pixel]);
                    }
                }
                2 => {
                    for index in 0..row_bytes {
                        row[index] = row[index].wrapping_add(previous[index]);
                    }
                }
                3 => {
                    for index in 0..row_bytes {
                        let left = if index >= bytes_per_pixel {
                            u16::from(row[index - bytes_per_pixel])
                        } else {
                            0
                        };
                        let up = u16::from(previous[index]);
                        row[index] = row[index].wrapping_add(((left + up) / 2) as u8);
                    }
                }
                4 => {
                    for index in 0..row_bytes {
                        let left = if index >= bytes_per_pixel {
                            row[index - bytes_per_pixel]
                        } else {
                            0
                        };
                        let up = previous[index];
                        let up_left = if index >= bytes_per_pixel {
                            previous[index - bytes_per_pixel]
                        } else {
                            0
                        };
                        row[index] = row[index].wrapping_add(paeth(left, up, up_left));
                    }
                }
                _ => return None,
            }
            let remaining = limit.saturating_sub(out.len());
            let take = row.len().min(remaining);
            out.extend_from_slice(&row[..take]);
            previous = row;
        }
        return Some(out);
    }
    Some(data)
}

fn tiff_predictor(
    mut data: Vec<u8>,
    row_bytes: usize,
    colors: usize,
    bits: usize,
    limit: usize,
) -> Vec<u8> {
    if limit < data.len() {
        data.truncate(limit);
    }
    if bits == 8 {
        let step = colors.max(1).min(row_bytes);
        let mut start = 0usize;
        while start < data.len() {
            let end = (start + row_bytes).min(data.len());
            let row = &mut data[start..end];
            for index in step..row.len() {
                row[index] = row[index].wrapping_add(row[index - step]);
            }
            start += row_bytes;
        }
    } else if bits == 16 {
        let step = colors.max(1) * 2;
        let mut start = 0usize;
        while start < data.len() {
            let end = (start + row_bytes).min(data.len());
            let row = &mut data[start..end];
            let mut index = step;
            while index + 1 < row.len() {
                let left = u16::from_be_bytes([row[index - step], row[index - step + 1]]);
                let current = u16::from_be_bytes([row[index], row[index + 1]]);
                let value = current.wrapping_add(left).to_be_bytes();
                row[index] = value[0];
                row[index + 1] = value[1];
                index += 2;
            }
            start += row_bytes;
        }
    } else if matches!(bits, 1 | 2 | 4) {
        let colors = colors.max(1);
        let mask = (1u8 << bits) - 1;
        let samples_per_byte = 8 / bits;
        let mut start = 0usize;
        while start < data.len() {
            let end = (start + row_bytes).min(data.len());
            let row = &mut data[start..end];
            let samples = row.len() * samples_per_byte;
            let mut index = colors;
            while index < samples {
                let byte = index / samples_per_byte;
                let slot = index % samples_per_byte;
                let shift = 8 - bits - slot * bits;
                let current = (row[byte] >> shift) & mask;
                let left_index = index - colors;
                let left_byte = left_index / samples_per_byte;
                let left_slot = left_index % samples_per_byte;
                let left_shift = 8 - bits - left_slot * bits;
                let left = (row[left_byte] >> left_shift) & mask;
                let value = current.wrapping_add(left) & mask;
                row[byte] = (row[byte] & !(mask << shift)) | (value << shift);
                index += 1;
            }
            start += row_bytes;
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiff_predictor_handles_packed_four_bit_samples() {
        // Two columns, 4-bit samples, two rows: each row stores [first, delta=1].
        let data = vec![0x12, 0x11];
        let config = PredictorConfig {
            predictor: 2,
            colors: 1,
            bits: 4,
            columns: 2,
            early_change: true,
        };
        let decoded = apply_predictor(data, config, 1024).unwrap();
        assert_eq!(decoded, vec![0x13, 0x12]);
    }

    #[test]
    fn ascii85_handles_z_groups_and_partial_final_group() {
        assert_eq!(ascii85_decode(b"z~>"), vec![0, 0, 0, 0]);
        assert_eq!(
            ascii85_decode(b"87cURD]j7BEbo80~>"),
            b"Hello world!".to_vec()
        );
        assert_eq!(ascii85_decode(b"z\n  ~>"), vec![0, 0, 0, 0]);
    }

    #[test]
    fn run_length_decode_handles_repeat_and_limit() {
        assert_eq!(
            run_length_decode(&[2, b'a', b'b', b'c', 254, b'x', 128], 10),
            b"abcxxx".to_vec()
        );
        assert_eq!(run_length_decode(&[2, b'a', b'b', b'c'], 2), b"ab".to_vec());
    }
}
