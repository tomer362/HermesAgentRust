//! ToUnicode CMap parsing and byte-to-text decoding for PDF fonts.
//! Bounded to a fixed number of tokens and map entries.

use std::collections::{BTreeMap, BTreeSet};

const MAX_CMAP_TOKENS: usize = 200_000;
const MAX_CMAP_ENTRIES: usize = 100_000;

fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b'\0' | b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_hex(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    for &byte in bytes {
        let Some(value) = hex_nibble(byte) else {
            continue;
        };
        if let Some(first) = high.take() {
            out.push((first << 4) | value);
        } else {
            high = Some(value);
        }
    }
    if let Some(first) = high {
        out.push(first << 4);
    }
    out
}

#[derive(Clone, Default)]
pub(super) struct CMap {
    map: BTreeMap<Vec<u8>, String>,
    lengths: Vec<usize>,
}

#[derive(Clone)]
pub(super) struct FontDecoder {
    cmap: Option<CMap>,
    two_byte: bool,
}

impl FontDecoder {
    pub(super) fn new(cmap: Option<CMap>, two_byte: bool) -> Self {
        Self { cmap, two_byte }
    }

    pub(super) fn decode(&self, bytes: &[u8]) -> String {
        decode_text(bytes, self.cmap.as_ref(), self.two_byte)
    }
}

fn decode_utf16be(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.len() == 1 {
        return char::from_u32(u32::from(bytes[0]))
            .unwrap_or('\u{fffd}')
            .to_string();
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
        .collect();
    char::decode_utf16(units)
        .map(|character| character.unwrap_or('\u{fffd}'))
        .collect()
}

pub(super) fn parse_cmap(data: &[u8]) -> CMap {
    let text = String::from_utf8_lossy(data);
    let tokens = tokenize_cmap(&text);
    let mut cmap = CMap::default();
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index].as_str() {
            "beginbfchar" => {
                index += 1;
                while index < tokens.len() && tokens[index] != "endbfchar" {
                    let src = parse_hex_token(&tokens[index]);
                    index += 1;
                    if index >= tokens.len() || tokens[index] == "endbfchar" {
                        break;
                    }
                    let dst = parse_hex_token(&tokens[index]);
                    index += 1;
                    if let (Some(src), Some(dst)) = (src, dst)
                        && cmap.map.len() < MAX_CMAP_ENTRIES
                    {
                        cmap.map.insert(src, decode_utf16be(&dst));
                    }
                }
            }
            "beginbfrange" => {
                index += 1;
                while index < tokens.len() && tokens[index] != "endbfrange" {
                    let start = parse_hex_token(&tokens[index]);
                    index += 1;
                    let end = tokens.get(index).and_then(|token| parse_hex_token(token));
                    index += 1;
                    let Some(start) = start else {
                        continue;
                    };
                    let Some(end) = end else {
                        continue;
                    };
                    if tokens.get(index).map(String::as_str) == Some("[") {
                        index += 1;
                        let mut code = bytes_to_u32(&start);
                        let last = bytes_to_u32(&end);
                        while index < tokens.len()
                            && tokens[index] != "]"
                            && tokens[index] != "endbfrange"
                        {
                            if let Some(dst) = parse_hex_token(&tokens[index])
                                && code <= last
                                && cmap.map.len() < MAX_CMAP_ENTRIES
                            {
                                cmap.map
                                    .insert(u32_to_bytes(code, start.len()), decode_utf16be(&dst));
                                code += 1;
                            }
                            index += 1;
                        }
                        if tokens.get(index).map(String::as_str) == Some("]") {
                            index += 1;
                        }
                    } else if let Some(dst) =
                        tokens.get(index).and_then(|token| parse_hex_token(token))
                    {
                        index += 1;
                        let start_code = bytes_to_u32(&start);
                        let end_code = bytes_to_u32(&end);
                        if end_code >= start_code && end_code - start_code <= 65_535 {
                            let width = start.len().max(1);
                            let mut dst_bytes = dst;
                            for code in start_code..=end_code {
                                if cmap.map.len() >= MAX_CMAP_ENTRIES {
                                    break;
                                }
                                cmap.map
                                    .insert(u32_to_bytes(code, width), decode_utf16be(&dst_bytes));
                                increment_bytes(&mut dst_bytes);
                            }
                        }
                    }
                }
            }
            "begincodespacerange" => {
                index += 1;
                while index < tokens.len() && tokens[index] != "endcodespacerange" {
                    if let Some(start) = parse_hex_token(&tokens[index])
                        && !cmap.lengths.contains(&start.len())
                    {
                        cmap.lengths.push(start.len());
                    }
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    let mut lengths: BTreeSet<usize> = cmap.map.keys().map(Vec::len).collect();
    for length in cmap.lengths.drain(..) {
        if (1..=4).contains(&length) {
            lengths.insert(length);
        }
    }
    cmap.lengths = lengths.into_iter().rev().collect();
    cmap
}

fn tokenize_cmap(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() && tokens.len() < MAX_CMAP_TOKENS {
        let byte = bytes[index];
        if is_whitespace(byte) {
            index += 1;
            continue;
        }
        if byte == b'%' {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if byte == b'<' {
            let start = index;
            index += 1;
            while index < bytes.len() && bytes[index] != b'>' {
                index += 1;
            }
            if index < bytes.len() {
                index += 1;
            }
            tokens.push(text[start..index].to_owned());
            continue;
        }
        if byte == b'[' || byte == b']' {
            tokens.push((byte as char).to_string());
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len()
            && !is_whitespace(bytes[index])
            && !matches!(bytes[index], b'<' | b'>' | b'[' | b']')
        {
            index += 1;
        }
        if start < index {
            tokens.push(text[start..index].to_owned());
        } else {
            index += 1;
        }
    }
    tokens
}

fn parse_hex_token(token: &str) -> Option<Vec<u8>> {
    let inner = token.strip_prefix('<')?.strip_suffix('>')?;
    Some(decode_hex(inner.as_bytes()))
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    let mut value = 0u32;
    for byte in bytes.iter().take(4) {
        value = (value << 8) | u32::from(*byte);
    }
    value
}

fn u32_to_bytes(value: u32, width: usize) -> Vec<u8> {
    let width = width.clamp(1, 4);
    let mut out = Vec::with_capacity(width);
    for shift in (0..width).rev() {
        out.push((value >> (shift * 8)) as u8);
    }
    out
}

fn increment_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut().rev() {
        if *byte == 0xff {
            *byte = 0;
        } else {
            *byte += 1;
            return;
        }
    }
}

pub(super) fn default_decode_bytes(bytes: &[u8], two_byte: bool) -> String {
    default_decode(bytes, two_byte)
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

fn default_decode(bytes: &[u8], two_byte: bool) -> String {
    let mut out = String::new();
    if two_byte {
        for pair in bytes.as_chunks::<2>().0 {
            let value = u16::from_be_bytes(*pair);
            if value == 0 {
                continue;
            }
            if let Some(character) = char::from_u32(u32::from(value)) {
                out.push(character);
            }
        }
    } else {
        for &byte in bytes {
            if byte == 0 || byte < 0x09 || (byte > 0x0d && byte < 0x20) {
                continue;
            }
            out.push(cp1252(byte));
        }
    }
    out
}

fn decode_text(bytes: &[u8], cmap: Option<&CMap>, two_byte: bool) -> String {
    if let Some(cmap) = cmap {
        if cmap.map.is_empty() {
            return default_decode(bytes, two_byte);
        }
        let mut out = String::new();
        let mut index = 0usize;
        while index < bytes.len() {
            let mut matched = false;
            for &length in &cmap.lengths {
                if index + length > bytes.len() {
                    continue;
                }
                if let Some(text) = cmap.map.get(&bytes[index..index + length]) {
                    out.push_str(text);
                    index += length;
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
            let fallback = cmap
                .lengths
                .iter()
                .rev()
                .find(|length| (1..=4).contains(*length))
                .copied()
                .unwrap_or(if two_byte { 2 } else { 1 });
            let end = (index + fallback).min(bytes.len());
            out.push_str(&default_decode(&bytes[index..end], two_byte));
            index = end;
        }
        return out;
    }
    default_decode(bytes, two_byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multibyte_bfrange_arrays_and_falls_back_cleanly() {
        let cmap = parse_cmap(
            b"begincmap\n2 begincodespacerange <0000> <ffff> endcodespacerange\n\
              1 beginbfrange <0041> <0042> [<4e00> <4e8c>] endbfrange\nendcmap\n",
        );
        assert_eq!(
            decode_text(&[0, 0x41, 0, 0x42], Some(&cmap), true),
            "一\u{4e8c}"
        );
        assert_eq!(
            decode_text(&[0, 0x99], Some(&cmap), true).chars().count(),
            1
        );
    }
}
