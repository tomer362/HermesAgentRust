//! Pure-Rust PDF text-layer extraction.
//!
//! The parser is deliberately bounded and tolerant: object scan + object
//! streams, page tree traversal, Flate/LZW/ASCIIHex/ASCII85/RunLength stream
//! filters with PNG/TIFF predictors, font `ToUnicode` CMaps, positioned text
//! layout and Markdown table reconstruction, form XObject recursion, image
//! placeholders, scanned-page coverage warnings, and page/output caps. It
//! performs no network or process access.

mod cmap;
mod content;
mod filters;
mod layout;

use std::collections::BTreeMap;

use cmap::{CMap, FontDecoder, parse_cmap_with_named};
use filters::PredictorConfig;

use super::{ExtractionError, comma_number, extraction_error, shell_quote};

const MAX_PDF_OBJECTS: usize = 200_000;
const MAX_PDF_PAGES: usize = 2_000;
const MAX_PDF_OUTPUT_CHARS: usize = 8 * 1024 * 1024;
pub(super) const MAX_DECODED_STREAM_BYTES: usize = 32 * 1024 * 1024;
const MAX_PDF_DEPTH: usize = 64;
const PDF_EMPTY_PAGE_CHARS: usize = 20;
const PDF_COVERAGE_MIN_EMPTY: usize = 2;
const PDF_COVERAGE_MIN_RATIO: f64 = 0.2;
const PDF_COVERAGE_ABSOLUTE_EMPTY: usize = 10;
const PDF_GAP_MAP_MAX_ENTRIES: usize = 20;
const PDF_GAP_CONTEXT_CHARS: usize = 60;

pub(super) struct PdfExtraction {
    pub text: String,
    pub pages: usize,
    pub empty_pages: usize,
    pub empty_page_numbers: Vec<usize>,
    pub truncated: bool,
    pub images: usize,
    pub tables: usize,
    pub table_continuations: usize,
    pub form_depth_limit_hits: usize,
    pub form_invocation_limit_hits: usize,
    pub form_cycle_skips: usize,
    pub form_decode_failures: usize,
}

#[derive(Clone, Debug)]
enum Value {
    Null,
    Bool,
    Number(f64),
    Name(String),
    String(Vec<u8>),
    Array(Vec<Value>),
    Dict(BTreeMap<String, Value>),
    Ref(u32),
}

impl Value {
    fn as_dict(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }
    fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }
    fn as_name(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            _ => None,
        }
    }
    fn as_number(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }
}

struct PdfParser<'a> {
    data: &'a [u8],
    position: usize,
}

fn is_whitespace(byte: u8) -> bool {
    matches!(byte, b'\0' | b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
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

fn decode_name(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'#'
            && index + 2 < bytes.len()
            && let (Some(hi), Some(lo)) =
                (hex_nibble(bytes[index + 1]), hex_nibble(bytes[index + 2]))
        {
            out.push(hi * 16 + lo);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl<'a> PdfParser<'a> {
    fn new(data: &'a [u8], position: usize) -> Self {
        Self { data, position }
    }

    fn skip_ws(&mut self) {
        loop {
            while self
                .data
                .get(self.position)
                .is_some_and(|byte| is_whitespace(*byte))
            {
                self.position += 1;
            }
            if self.data.get(self.position) == Some(&b'%') {
                while let Some(byte) = self.data.get(self.position) {
                    self.position += 1;
                    if *byte == b'\n' || *byte == b'\r' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_PDF_DEPTH {
            return None;
        }
        self.skip_ws();
        let byte = *self.data.get(self.position)?;
        match byte {
            b'/' => {
                self.position += 1;
                let start = self.position;
                while let Some(&next) = self.data.get(self.position) {
                    if is_whitespace(next) || is_delimiter(next) {
                        break;
                    }
                    self.position += 1;
                }
                Some(Value::Name(decode_name(&self.data[start..self.position])))
            }
            b'(' => self.parse_literal_string(),
            b'[' => {
                self.position += 1;
                let mut items = Vec::new();
                loop {
                    self.skip_ws();
                    match self.data.get(self.position) {
                        Some(b']') => {
                            self.position += 1;
                            break;
                        }
                        None => break,
                        _ => {
                            if items.len() > 100_000 {
                                return None;
                            }
                            items.push(self.parse_value(depth + 1)?);
                        }
                    }
                }
                Some(Value::Array(items))
            }
            b'<' => {
                if self.data.get(self.position..self.position + 2) == Some(b"<<") {
                    self.position += 2;
                    let mut dict = BTreeMap::new();
                    let mut entries = 0usize;
                    loop {
                        self.skip_ws();
                        if self.data.get(self.position..self.position + 2) == Some(b">>") {
                            self.position += 2;
                            break;
                        }
                        if self.data.get(self.position).copied() != Some(b'/') {
                            return None;
                        }
                        let Some(Value::Name(key)) = self.parse_value(depth + 1) else {
                            return None;
                        };
                        let value = self.parse_value(depth + 1)?;
                        entries += 1;
                        if entries > 50_000 {
                            return None;
                        }
                        dict.insert(key, value);
                    }
                    Some(Value::Dict(dict))
                } else {
                    self.position += 1;
                    let start = self.position;
                    while let Some(&next) = self.data.get(self.position) {
                        self.position += 1;
                        if next == b'>' {
                            return Some(Value::String(decode_hex(
                                &self.data[start..self.position - 1],
                            )));
                        }
                    }
                    Some(Value::String(decode_hex(&self.data[start..self.position])))
                }
            }
            b')' | b']' | b'>' | b'{' | b'}' => {
                self.position += 1;
                Some(Value::Null)
            }
            b'%' => {
                self.skip_ws();
                self.parse_value(depth)
            }
            b't' if self.data.get(self.position..self.position + 4) == Some(b"true") => {
                self.position += 4;
                Some(Value::Bool)
            }
            b'f' if self.data.get(self.position..self.position + 5) == Some(b"false") => {
                self.position += 5;
                Some(Value::Bool)
            }
            b'n' if self.data.get(self.position..self.position + 4) == Some(b"null") => {
                self.position += 4;
                Some(Value::Null)
            }
            _ => self.parse_number_or_ref(),
        }
    }

    fn parse_literal_string(&mut self) -> Option<Value> {
        self.position += 1;
        let mut out = Vec::new();
        let mut depth = 1usize;
        while let Some(&byte) = self.data.get(self.position) {
            self.position += 1;
            match byte {
                b'(' => {
                    depth += 1;
                    out.push(byte);
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(Value::String(out));
                    }
                    out.push(byte);
                }
                b'\\' => {
                    let next = *self.data.get(self.position)?;
                    self.position += 1;
                    match next {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0c),
                        b'(' => out.push(b'('),
                        b')' => out.push(b')'),
                        b'\\' => out.push(b'\\'),
                        b'\r' => {
                            if self.data.get(self.position) == Some(&b'\n') {
                                self.position += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut value = u16::from(next - b'0');
                            for _ in 0..2 {
                                if let Some(&digit @ b'0'..=b'7') = self.data.get(self.position) {
                                    value = value * 8 + u16::from(digit - b'0');
                                    self.position += 1;
                                } else {
                                    break;
                                }
                            }
                            out.push((value & 0xff) as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'\r' => {
                    if self.data.get(self.position) == Some(&b'\n') {
                        self.position += 1;
                    }
                    out.push(b'\n');
                }
                other => out.push(other),
            }
        }
        Some(Value::String(out))
    }

    fn parse_number_or_ref(&mut self) -> Option<Value> {
        let start = self.position;
        let first = *self.data.get(self.position)?;
        if !matches!(first, b'+' | b'-' | b'.' | b'0'..=b'9') {
            // Unknown keyword/operator: consume one token.
            while let Some(&byte) = self.data.get(self.position) {
                if is_whitespace(byte) || is_delimiter(byte) {
                    break;
                }
                self.position += 1;
            }
            if self.position == start {
                self.position += 1;
            }
            return Some(Value::Null);
        }
        let token_start = self.position;
        if matches!(first, b'+' | b'-') {
            self.position += 1;
        }
        let mut saw_dot = false;
        while let Some(&byte) = self.data.get(self.position) {
            match byte {
                b'0'..=b'9' => self.position += 1,
                b'.' if !saw_dot => {
                    saw_dot = true;
                    self.position += 1;
                }
                _ => break,
            }
        }
        let token = &self.data[token_start..self.position];
        let text = std::str::from_utf8(token).ok();
        let value = text.and_then(|text| text.parse::<f64>().ok());
        let is_integer = !saw_dot && !token.is_empty();
        if is_integer && let Ok(first_number) = token_to_i64(token) {
            let saved = self.position;
            self.skip_ws();
            let second_start = self.position;
            let mut digits = false;
            while self
                .data
                .get(self.position)
                .is_some_and(|byte| byte.is_ascii_digit())
            {
                self.position += 1;
                digits = true;
            }
            if digits {
                let second_token = &self.data[second_start..self.position];
                self.skip_ws();
                if self.data.get(self.position) == Some(&b'R')
                    && self
                        .data
                        .get(self.position + 1)
                        .is_none_or(|byte| is_whitespace(*byte) || is_delimiter(*byte))
                {
                    let _ = token_to_i64(second_token);
                    if let Ok(first_u32) = u32::try_from(first_number) {
                        self.position += 1;
                        return Some(Value::Ref(first_u32));
                    }
                }
            }
            self.position = saved;
        }
        // Restore a sane position for malformed numbers.
        if self.position == token_start {
            self.position += 1;
        }
        Some(value.map_or(Value::Null, Value::Number))
    }
}

fn token_to_i64(token: &[u8]) -> Result<i64, ()> {
    std::str::from_utf8(token)
        .ok()
        .and_then(|text| text.parse::<i64>().ok())
        .ok_or(())
}

struct PdfObject {
    value: Value,
    stream: Option<Vec<u8>>,
}

fn find_object_header(data: &[u8], from: usize) -> Option<(usize, u32, u32, usize)> {
    let mut index = from;
    while index + 3 <= data.len() {
        if &data[index..index + 3] == b"obj"
            && (index == 0 || is_whitespace(data[index - 1]) || is_delimiter(data[index - 1]))
            && data
                .get(index + 3)
                .is_none_or(|byte| is_whitespace(*byte) || is_delimiter(*byte))
        {
            // Walk back: gen ws objnum
            let mut cursor = index;
            let mut steps = 0;
            while cursor > 0 && is_whitespace(data[cursor - 1]) && steps < 64 {
                cursor -= 1;
                steps += 1;
            }
            let gen_end = cursor;
            while cursor > 0 && data[cursor - 1].is_ascii_digit() && gen_end - cursor < 10 {
                cursor -= 1;
            }
            let gen_start = cursor;
            if gen_start == gen_end {
                index += 3;
                continue;
            }
            let mut ws = 0;
            while cursor > 0 && is_whitespace(data[cursor - 1]) && ws < 64 {
                cursor -= 1;
                ws += 1;
            }
            if ws == 0 {
                index += 3;
                continue;
            }
            let num_end = cursor;
            while cursor > 0 && data[cursor - 1].is_ascii_digit() && num_end - cursor < 10 {
                cursor -= 1;
            }
            let num_start = cursor;
            if num_start == num_end {
                index += 3;
                continue;
            }
            let object_number = std::str::from_utf8(&data[num_start..num_end])
                .ok()
                .and_then(|text| text.parse::<u32>().ok());
            let generation = std::str::from_utf8(&data[gen_start..gen_end])
                .ok()
                .and_then(|text| text.parse::<u32>().ok());
            if let (Some(object_number), Some(generation)) = (object_number, generation) {
                return Some((num_start, object_number, generation, index + 3));
            }
        }
        index += 1;
    }
    None
}

fn find_token(data: &[u8], token: &[u8], from: usize) -> Option<usize> {
    if from >= data.len() {
        return None;
    }
    data.get(from..)?
        .windows(token.len())
        .position(|window| window == token)
        .map(|offset| from + offset)
}

fn parse_objects(data: &[u8]) -> BTreeMap<u32, PdfObject> {
    let mut objects = BTreeMap::new();
    let mut cursor = 0usize;
    while cursor < data.len() {
        let Some((_, number, _generation, after_obj)) = find_object_header(data, cursor) else {
            break;
        };
        if objects.len() >= MAX_PDF_OBJECTS {
            break;
        }
        let mut parser = PdfParser::new(data, after_obj);
        let Some(value) = parser.parse_value(0) else {
            cursor = after_obj;
            continue;
        };
        let mut position = parser.position;
        while position < data.len() && is_whitespace(data[position]) {
            position += 1;
        }
        let mut stream = None;
        let mut object_end = None;
        if data.get(position..position + 6) == Some(b"stream") {
            let mut stream_start = position + 6;
            if data.get(stream_start..stream_start + 2) == Some(b"\r\n") {
                stream_start += 2;
            } else if data.get(stream_start) == Some(&b'\n') {
                stream_start += 1;
            }
            let dict_length = value
                .as_dict()
                .and_then(|dict| dict.get("Length"))
                .and_then(Value::as_number)
                .filter(|number| *number >= 0.0)
                .map(|number| number as usize);
            let endstream_search = find_token(data, b"endstream", stream_start);
            let (stream_end, after_stream) = match dict_length {
                Some(length)
                    if stream_start
                        .checked_add(length)
                        .is_some_and(|end| end <= data.len())
                        && {
                            let end = stream_start + length;
                            let mut probe = end;
                            while probe < data.len()
                                && is_whitespace(data[probe])
                                && probe < end + 4
                            {
                                probe += 1;
                            }
                            data.get(probe..probe + 9) == Some(b"endstream")
                        } =>
                {
                    let end = stream_start + length;
                    let mut probe = end;
                    while probe < data.len() && is_whitespace(data[probe]) && probe < end + 4 {
                        probe += 1;
                    }
                    (end, Some(probe + 9))
                }
                _ => match endstream_search {
                    Some(end) => (end, Some(end + 9)),
                    None => (data.len(), None),
                },
            };
            stream = Some(data[stream_start..stream_end.min(data.len())].to_vec());
            object_end =
                after_stream.and_then(|after| find_token(data, b"endobj", after).map(|p| p + 6));
        }
        let end = object_end
            .or_else(|| find_token(data, b"endobj", position).map(|p| p + 6))
            .unwrap_or((position + 1).min(data.len()));
        objects.insert(number, PdfObject { value, stream });
        cursor = end.max(after_obj);
    }
    // Expand object streams (`/Type /ObjStm`) after the direct scan.
    let objstm_numbers: Vec<u32> = objects
        .iter()
        .filter(|(_, object)| {
            object
                .value
                .as_dict()
                .and_then(|dict| dict.get("Type"))
                .and_then(Value::as_name)
                == Some("ObjStm")
        })
        .map(|(number, _)| *number)
        .collect();
    for number in objstm_numbers {
        let Some(object) = objects.get(&number) else {
            continue;
        };
        let Some(decoded) = decode_stream(&objects, object) else {
            continue;
        };
        let Some(dict) = object.value.as_dict() else {
            continue;
        };
        let count = dict
            .get("N")
            .and_then(|value| resolve(&objects, value))
            .and_then(Value::as_number)
            .unwrap_or(0.0) as usize;
        let first = dict
            .get("First")
            .and_then(|value| resolve(&objects, value))
            .and_then(Value::as_number)
            .unwrap_or(0.0) as usize;
        if first > decoded.len() || count > 100_000 {
            continue;
        }
        if objects.len() >= MAX_PDF_OBJECTS {
            continue;
        }
        let header = String::from_utf8_lossy(&decoded[..first]);
        let numbers: Vec<usize> = header
            .split_whitespace()
            .take(
                MAX_PDF_OBJECTS
                    .saturating_sub(objects.len())
                    .saturating_mul(2)
                    .min(200_000),
            )
            .filter_map(|token| token.parse().ok())
            .collect();
        for pair in numbers.as_chunks::<2>().0.iter().take(count) {
            if objects.len() >= MAX_PDF_OBJECTS {
                break;
            }
            let (obj_number, offset) = (pair[0] as u32, pair[1]);
            if objects.contains_key(&obj_number) {
                continue;
            }
            let Some(start) = first
                .checked_add(offset)
                .filter(|start| *start < decoded.len())
            else {
                continue;
            };
            let mut parser = PdfParser::new(&decoded, start);
            if let Some(value) = parser.parse_value(0) {
                objects.insert(
                    obj_number,
                    PdfObject {
                        value,
                        stream: None,
                    },
                );
            }
        }
    }
    objects
}

fn resolve<'a>(objects: &'a BTreeMap<u32, PdfObject>, value: &'a Value) -> Option<&'a Value> {
    let mut current = value;
    for _ in 0..8 {
        match current {
            Value::Ref(number) => {
                current = &objects.get(number)?.value;
            }
            _ => return Some(current),
        }
    }
    None
}

fn resolve_dict<'a>(
    objects: &'a BTreeMap<u32, PdfObject>,
    value: &'a Value,
) -> Option<&'a BTreeMap<String, Value>> {
    resolve(objects, value)?.as_dict()
}

fn predictor_config(
    objects: &BTreeMap<u32, PdfObject>,
    dict: Option<&BTreeMap<String, Value>>,
) -> PredictorConfig {
    let Some(dict) = dict else {
        return PredictorConfig::default();
    };
    let number = |key: &str, default: usize| {
        dict.get(key)
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_number)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value as usize)
            .unwrap_or(default)
    };
    PredictorConfig {
        predictor: number("Predictor", 1),
        colors: number("Colors", 1),
        bits: number("BitsPerComponent", 8),
        columns: number("Columns", 1),
        early_change: number("EarlyChange", 1) != 0,
    }
}

fn decode_stream(objects: &BTreeMap<u32, PdfObject>, object: &PdfObject) -> Option<Vec<u8>> {
    let raw = object.stream.as_ref()?;
    let Some(dict) = object.value.as_dict() else {
        return Some(raw.clone());
    };
    let mut filters = Vec::new();
    match dict.get("Filter") {
        None => return Some(raw.clone()),
        Some(value) => match resolve(objects, value)? {
            Value::Name(name) => filters.push(name.clone()),
            Value::Array(items) => {
                for item in items {
                    let name = resolve(objects, item)?.as_name()?;
                    filters.push(name.to_owned());
                }
            }
            _ => return None,
        },
    }
    let decode_parms = dict.get("DecodeParms");
    let mut current = raw.clone();
    let limit = MAX_DECODED_STREAM_BYTES;
    for (index, filter) in filters.iter().enumerate() {
        let parm_dict = match decode_parms.and_then(|value| resolve(objects, value)) {
            Some(Value::Array(items)) => items
                .get(index)
                .and_then(|item| resolve_dict(objects, item)),
            Some(Value::Dict(_)) if index == 0 => {
                decode_parms.and_then(|value| resolve_dict(objects, value))
            }
            _ => None,
        };
        let config = predictor_config(objects, parm_dict);
        current = match filter.as_str() {
            "FlateDecode" | "Fl" => {
                let decoded = filters::flate_decode(&current, limit)?;
                filters::apply_predictor(decoded, config, limit)?
            }
            "LZWDecode" | "LZW" => {
                let decoded = filters::lzw_decode(&current, config.early_change, limit)?;
                filters::apply_predictor(decoded, config, limit)?
            }
            "ASCIIHexDecode" | "AHx" => {
                let end = current
                    .iter()
                    .position(|byte| *byte == b'>')
                    .unwrap_or(current.len());
                decode_hex(&current[..end])
            }
            "ASCII85Decode" | "A85" => filters::ascii85_decode(&current),
            "RunLengthDecode" | "RL" => filters::run_length_decode(&current, limit),
            "Crypt" => {
                let identity = parm_dict.is_none_or(|dict| {
                    dict.get("Name")
                        .and_then(|value| resolve(objects, value))
                        .and_then(Value::as_name)
                        .is_none_or(|name| name == "Identity")
                });
                if identity {
                    current
                } else {
                    return None;
                }
            }
            _ => return None,
        };
    }
    Some(current)
}

fn named_cmap_objects(objects: &BTreeMap<u32, PdfObject>) -> BTreeMap<String, u32> {
    let mut named = BTreeMap::new();
    for (number, object) in objects {
        let Some(dict) = object.value.as_dict() else {
            continue;
        };
        if dict
            .get("Type")
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_name)
            != Some("CMap")
        {
            continue;
        }
        if let Some(name) = dict
            .get("CMapName")
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_name)
        {
            named.insert(name.to_owned(), *number);
        }
    }
    named
}

fn named_cmap_bytes(
    objects: &BTreeMap<u32, PdfObject>,
    named: &BTreeMap<String, u32>,
    name: &str,
) -> Option<Vec<u8>> {
    let number = named.get(name)?;
    let object = objects.get(number)?;
    decode_stream(objects, object)
}

fn parse_cmap_from_number(
    objects: &BTreeMap<u32, PdfObject>,
    named: &BTreeMap<String, u32>,
    number: u32,
    depth: usize,
) -> Option<CMap> {
    if depth > 4 {
        return None;
    }
    let object = objects.get(&number)?;
    let dict = object.value.as_dict()?;
    let data = decode_stream(objects, object)?;
    let mut cmap = parse_cmap_with_named(&data, &|name| named_cmap_bytes(objects, named, name));
    if let Some(base) = dict.get("UseCMap") {
        let base_cmap = match base {
            Value::Ref(reference) => parse_cmap_from_number(objects, named, *reference, depth + 1),
            Value::Name(name) => {
                if matches!(name.as_str(), "Identity-H" | "Identity-V") {
                    Some(parse_cmap_with_named(
                        b"begincmap\n/Identity-H usecmap\nendcmap\n",
                        &|_| None,
                    ))
                } else {
                    let name = name.clone();
                    named.get(&name).copied().and_then(|number| {
                        parse_cmap_from_number(objects, named, number, depth + 1)
                    })
                }
            }
            _ => None,
        };
        if let Some(base_cmap) = base_cmap {
            cmap.merge_base(&base_cmap);
        }
    }
    Some(cmap)
}

fn parse_page_fonts(
    objects: &BTreeMap<u32, PdfObject>,
    resources: Option<&Value>,
) -> BTreeMap<String, FontDecoder> {
    let mut fonts = BTreeMap::new();
    let Some(resources) = resources.and_then(|value| resolve_dict(objects, value)) else {
        return fonts;
    };
    let Some(font_dict) = resources
        .get("Font")
        .and_then(|value| resolve_dict(objects, value))
    else {
        return fonts;
    };
    let named_cmaps = named_cmap_objects(objects);
    for (name, value) in font_dict {
        let Some(font) = resolve_dict(objects, value) else {
            continue;
        };
        let two_byte = font
            .get("Subtype")
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_name)
            == Some("Type0");
        let cmap = font.get("ToUnicode").and_then(|value| match value {
            Value::Ref(number) => parse_cmap_from_number(objects, &named_cmaps, *number, 0),
            _ => None,
        });
        fonts.insert(name.clone(), FontDecoder::new(cmap, two_byte));
    }
    fonts
}

fn page_contents(objects: &BTreeMap<u32, PdfObject>, value: Option<&Value>) -> Vec<u8> {
    let Some(value) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match value {
        Value::Array(items) => {
            for item in items {
                let mut bytes = page_content_bytes(objects, item);
                if !bytes.is_empty() {
                    out.append(&mut bytes);
                    out.push(b'\n');
                }
            }
        }
        _ => {
            out = page_content_bytes(objects, value);
        }
    }
    out
}

fn page_content_bytes(objects: &BTreeMap<u32, PdfObject>, value: &Value) -> Vec<u8> {
    let Some(resolved) = resolve(objects, value) else {
        return Vec::new();
    };
    if let Some(items) = resolved.as_array() {
        return items
            .iter()
            .flat_map(|item| page_content_bytes(objects, item))
            .collect();
    }
    if let Value::Ref(number) = value
        && let Some(object) = objects.get(number)
    {
        return decode_stream(objects, object).unwrap_or_default();
    }
    Vec::new()
}

struct PageInfo {
    resources: Option<Value>,
    contents: Option<Value>,
}

fn collect_pages(
    objects: &BTreeMap<u32, PdfObject>,
    node: &Value,
    inherited_resources: Option<&Value>,
    pages: &mut Vec<PageInfo>,
    total: &mut usize,
    depth: usize,
) {
    if depth > MAX_PDF_DEPTH {
        return;
    }
    let Some(dict) = resolve_dict(objects, node) else {
        return;
    };
    let resources = dict.get("Resources").or(inherited_resources).cloned();
    let kind = dict
        .get("Type")
        .and_then(|value| resolve(objects, value))
        .and_then(Value::as_name);
    if kind == Some("Pages") || (kind.is_none() && dict.contains_key("Kids")) {
        if let Some(kids) = dict
            .get("Kids")
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_array)
        {
            for kid in kids {
                collect_pages(objects, kid, resources.as_ref(), pages, total, depth + 1);
                if *total > MAX_PDF_PAGES * 4 {
                    break;
                }
            }
        }
        return;
    }
    if kind == Some("Page") || kind.is_none() {
        *total += 1;
        if pages.len() < MAX_PDF_PAGES {
            pages.push(PageInfo {
                resources,
                contents: dict.get("Contents").cloned(),
            });
        }
    }
}

fn page_list(objects: &BTreeMap<u32, PdfObject>) -> (Vec<PageInfo>, usize) {
    let mut pages = Vec::new();
    let mut total = 0usize;
    let mut root_pages = None;
    for object in objects.values() {
        let Some(dict) = object.value.as_dict() else {
            continue;
        };
        if dict.get("Type").and_then(Value::as_name) == Some("Catalog")
            && let Some(pages_ref) = dict.get("Pages")
        {
            root_pages = Some(pages_ref);
            break;
        }
    }
    if let Some(root) = root_pages {
        collect_pages(objects, root, None, &mut pages, &mut total, 0);
    }
    if pages.is_empty() {
        total = 0;
        for object in objects.values() {
            let Some(dict) = object.value.as_dict() else {
                continue;
            };
            if dict.get("Type").and_then(Value::as_name) == Some("Page") {
                total += 1;
                if pages.len() < MAX_PDF_PAGES {
                    pages.push(PageInfo {
                        resources: dict.get("Resources").cloned(),
                        contents: dict.get("Contents").cloned(),
                    });
                }
            }
        }
    }
    (pages, total)
}

fn is_encrypted(data: &[u8], objects: &BTreeMap<u32, PdfObject>) -> bool {
    let mut search_from = 0usize;
    while let Some(found) = find_token(data, b"trailer", search_from) {
        search_from = found + 7;
        let mut parser = PdfParser::new(data, search_from);
        if let Some(Value::Dict(dict)) = parser.parse_value(0)
            && dict.contains_key("Encrypt")
        {
            return true;
        }
    }
    objects.values().any(|object| {
        object.value.as_dict().is_some_and(|dict| {
            dict.contains_key("Encrypt")
                && matches!(
                    dict.get("Type").and_then(Value::as_name),
                    Some("XRef" | "Catalog")
                )
        })
    })
}

fn gap_map(counts: &[usize], texts: &[String], empty: &[usize]) -> String {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &page in empty {
        if let Some(last) = runs.last_mut()
            && last.1 + 1 == page
        {
            last.1 = page;
        } else {
            runs.push((page, page));
        }
    }
    let mut lines = Vec::new();
    for &(a, b) in runs.iter().take(PDF_GAP_MAP_MAX_ENTRIES) {
        let mut label = String::new();
        for previous in (0..a.saturating_sub(1)).rev() {
            if counts.get(previous).copied().unwrap_or(0) >= PDF_EMPTY_PAGE_CHARS {
                let snippet: String = texts
                    .get(previous)
                    .map(String::as_str)
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(PDF_GAP_CONTEXT_CHARS)
                    .collect();
                label = format!(" — after \"{snippet}\" (p{})", previous + 1);
                break;
            }
        }
        let span = if a == b {
            format!("page {a}")
        } else {
            format!("pages {a}-{b}")
        };
        let count = b - a + 1;
        lines.push(format!(
            "  {span} ({count} page{}){label}",
            if count == 1 { "" } else { "s" }
        ));
    }
    if runs.len() > PDF_GAP_MAP_MAX_ENTRIES {
        let remaining = &runs[PDF_GAP_MAP_MAX_ENTRIES..];
        let pages: usize = remaining.iter().map(|(a, b)| b - a + 1).sum();
        lines.push(format!("  … {} more gaps ({pages} pages)", remaining.len()));
    }
    lines.join("\n")
}

fn table_header_cells(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('|')?.strip_suffix('|')?;
    Some(
        inner
            .split('|')
            .map(|cell| cell.trim().replace("\\|", "|"))
            .collect(),
    )
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') {
        return false;
    }
    let Some(cells) = table_header_cells(trimmed) else {
        return false;
    };
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let cell = cell.trim();
            !cell.is_empty()
                && cell
                    .chars()
                    .all(|character| matches!(character, '-' | ':' | ' '))
                && cell.contains('-')
        })
}

struct PageTableInfo {
    leading_header: Option<Vec<String>>,
    last_header: Option<Vec<String>>,
    ends_table_row: bool,
}

fn page_table_info(text: &str) -> PageTableInfo {
    let lines: Vec<&str> = text.lines().collect();
    let leading_header = if lines.len() >= 2
        && is_table_separator(lines[1])
        && let Some(header) = table_header_cells(lines[0])
    {
        Some(header)
    } else {
        None
    };
    let mut last_header = None;
    let mut index = 0usize;
    while index < lines.len() {
        if index + 1 < lines.len()
            && is_table_separator(lines[index + 1])
            && let Some(header) = table_header_cells(lines[index])
        {
            last_header = Some(header);
            index += 2;
            continue;
        }
        index += 1;
    }
    let last_line = lines
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim())
        .unwrap_or("");
    let ends_table_row =
        last_line.starts_with('|') && !is_table_separator(last_line) && last_header.is_some();
    PageTableInfo {
        leading_header,
        last_header,
        ends_table_row,
    }
}

fn render_pages_with_table_continuations(pages: &[content::PageExtraction]) -> (String, usize) {
    let mut body = String::new();
    let mut previous_header: Option<Vec<String>> = None;
    let mut previous_ended_table = false;
    let mut continuations = 0usize;
    for page in pages {
        let trimmed = page.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let info = page_table_info(trimmed);
        let continues_table = previous_ended_table
            && info.leading_header.as_ref().is_some_and(|header| {
                previous_header
                    .as_ref()
                    .is_some_and(|previous| previous == header)
            });
        if continues_table {
            let rest: Vec<&str> = trimmed.lines().skip(2).collect();
            let rest = rest.join("\n");
            if !rest.trim().is_empty() {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(rest.trim_end());
            }
            continuations += 1;
        } else {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str(trimmed);
        }
        if info.last_header.is_some() {
            previous_header = info.last_header;
        }
        previous_ended_table = info.ends_table_row;
    }
    (body, continuations)
}

fn coverage_note(display_path: &str, pages: &[content::PageExtraction]) -> (String, usize) {
    if pages.len() < 2 {
        let blank = pages.iter().filter(|page| page.text_chars == 0).count();
        return (String::new(), blank);
    }
    let counts: Vec<usize> = pages.iter().map(|page| page.text_chars).collect();
    let texts: Vec<String> = pages.iter().map(|page| page.text.clone()).collect();
    let empty: Vec<usize> = counts
        .iter()
        .enumerate()
        .filter_map(|(index, count)| (*count < PDF_EMPTY_PAGE_CHARS).then_some(index + 1))
        .collect();
    let total = counts.len();
    let n_empty = empty.len();
    let enough = n_empty as f64 / total as f64 >= PDF_COVERAGE_MIN_RATIO
        || n_empty >= PDF_COVERAGE_ABSOLUTE_EMPTY;
    if n_empty < PDF_COVERAGE_MIN_EMPTY || !enough {
        return (String::new(), n_empty);
    }
    let quoted = shell_quote(display_path);
    let note = format!(
        "[EXTRACTION COVERAGE WARNING: {n_empty} of {total} pages in this PDF yielded no text. \
Those pages are likely scanned images (or blank) — their content is MISSING from the extracted text below, \
even where section headers appear with empty bodies. Unreadable gaps, each labeled with the last text extracted before it:\n{}\n\
Decide which gaps you actually need — do NOT OCR or render everything. For the gaps that matter, render just that range with \
`pdftoppm -jpeg -r 150 -f <first> -l <last> {quoted} $TMPDIR/page` and inspect each image with the vision_analyze tool, \
or use the ocr-and-documents skill (marker-pdf) for bulk OCR of large ranges.]\n",
        gap_map(&counts, &texts, &empty)
    );
    (note, n_empty)
}

pub(super) fn extract(data: &[u8], display_path: &str) -> Result<PdfExtraction, ExtractionError> {
    if !data.windows(5).take(1024).any(|window| window == b"%PDF-") {
        return Err(extraction_error("Not a valid PDF: missing %PDF- header"));
    }
    let objects = parse_objects(data);
    if objects.is_empty() {
        return Err(extraction_error("Not a valid PDF: no objects found"));
    }
    if is_encrypted(data, &objects) {
        return Err(extraction_error(
            "PDF is encrypted and cannot be decrypted offline without a password",
        ));
    }
    let (pages, total_pages) = page_list(&objects);
    if pages.is_empty() {
        return Err(extraction_error("Not a valid PDF: no page objects found"));
    }
    let mut page_texts: Vec<content::PageExtraction> = Vec::new();
    let mut used_chars = 0usize;
    let mut output_truncated = false;
    let mut total_images = 0usize;
    let mut total_tables = 0usize;
    let mut form_depth_limit_hits = 0usize;
    let mut form_invocation_limit_hits = 0usize;
    let mut form_cycle_skips = 0usize;
    let mut form_decode_failures = 0usize;
    for page in &pages {
        if used_chars >= MAX_PDF_OUTPUT_CHARS {
            output_truncated = true;
            break;
        }
        let content = page_contents(&objects, page.contents.as_ref());
        let remaining = MAX_PDF_OUTPUT_CHARS.saturating_sub(used_chars);
        let extraction =
            content::extract_page_text(&content, &objects, page.resources.as_ref(), remaining);
        used_chars = used_chars.saturating_add(extraction.text.chars().count());
        total_images = total_images.saturating_add(extraction.images);
        total_tables = total_tables.saturating_add(extraction.tables);
        form_depth_limit_hits =
            form_depth_limit_hits.saturating_add(extraction.form_depth_limit_hits);
        form_invocation_limit_hits =
            form_invocation_limit_hits.saturating_add(extraction.form_invocation_limit_hits);
        form_cycle_skips = form_cycle_skips.saturating_add(extraction.form_cycle_skips);
        form_decode_failures = form_decode_failures.saturating_add(extraction.form_decode_failures);
        output_truncated |= extraction.truncated;
        page_texts.push(extraction);
    }
    if page_texts.is_empty() {
        return Err(extraction_error("PDF contains no extractable text"));
    }
    let extracted_pages = page_texts.len();
    let total_pages = total_pages.max(extracted_pages);
    let truncated = output_truncated || total_pages > extracted_pages;
    let (note, empty_pages) = coverage_note(display_path, &page_texts);
    let empty_page_numbers: Vec<usize> = page_texts
        .iter()
        .enumerate()
        .filter_map(|(index, page)| (page.text_chars < PDF_EMPTY_PAGE_CHARS).then_some(index + 1))
        .collect();
    let (rendered_body, table_continuations) = render_pages_with_table_continuations(&page_texts);
    let all_empty = page_texts
        .iter()
        .all(|page| page.text_chars == 0 || page.text.trim().is_empty());
    if all_empty {
        let page_list = if extracted_pages == 1 {
            "1".to_owned()
        } else {
            format!("1-{extracted_pages}")
        };
        let quoted = shell_quote(display_path);
        let mut text = format!(
            "[NEEDS OCR: pages {page_list} of this PDF are scanned images with no text layer — their content is MISSING below. \
If the missing pages matter: render just those pages with `pdftoppm -jpeg -r 150 -f <first> -l <last> {quoted} $TMPDIR/page` \
and inspect via vision_analyze, or check whether an OCR skill is available (skills_list).]\n"
        );
        if !rendered_body.is_empty() {
            text.push_str(&rendered_body);
            text.push('\n');
        }
        return Ok(PdfExtraction {
            text,
            pages: total_pages,
            empty_pages,
            empty_page_numbers,
            truncated,
            images: total_images,
            tables: total_tables,
            table_continuations,
            form_depth_limit_hits,
            form_invocation_limit_hits,
            form_cycle_skips,
            form_decode_failures,
        });
    }
    let mut text = String::new();
    if truncated && total_pages > extracted_pages {
        text.push_str(&format!(
            "[EXTRACTION TRUNCATED: showing the first {extracted_pages} of {total_pages} pages ({} pages is the bound).]\n",
            MAX_PDF_PAGES
        ));
    }
    if !note.is_empty() {
        text.push_str(&note);
    }
    let mut body = rendered_body;
    if output_truncated {
        body.push_str(&format!(
            "\n\n… [PDF extraction truncated at {} characters]",
            comma_number(MAX_PDF_OUTPUT_CHARS)
        ));
    }
    text.push_str(&body);
    if text.trim().is_empty() {
        return Err(extraction_error("PDF contains no extractable text"));
    }
    Ok(PdfExtraction {
        text,
        pages: total_pages,
        empty_pages,
        empty_page_numbers,
        truncated,
        images: total_images,
        tables: total_tables,
        table_continuations,
        form_depth_limit_hits,
        form_invocation_limit_hits,
        form_cycle_skips,
        form_decode_failures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pdf_with(content: &str) -> Vec<u8> {
        format!(
            "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
             2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
             3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
             4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n%%EOF\n",
            content.len(),
            content
        )
        .into_bytes()
    }

    #[test]
    fn extracts_simple_page_text_and_hex_strings() {
        let data = pdf_with("BT /F1 12 Tf 72 720 Td (Hello) Tj 0 -14 Td <576f726c64> Tj ET");
        let result = extract(&data, "sample.pdf").unwrap();
        assert!(result.text.contains("Hello"), "{}", result.text);
        assert!(result.text.contains("World"), "{}", result.text);
        assert_eq!(result.pages, 1);
        assert_eq!(result.empty_pages, 0);
    }

    #[test]
    fn applies_to_unicode_cmap_and_tj_spacing() {
        let cmap = b"begincmap\n1 begincodespacerange <00> <ff> endcodespacerange\n2 beginbfchar <41> <03a9> <42> <0042> endbfchar\nendcmap\n";
        // Use stored (uncompressed) stream for the CMap and content.
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(b"3 0 obj << /Type /Page /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >> endobj\n");
        let content = b"BT /F1 12 Tf (AB) Tj [(A) -200 (B)] TJ ET";
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                content.len(),
                String::from_utf8_lossy(content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            format!(
                "5 0 obj << /Type /Font /Subtype /Type1 /ToUnicode 6 0 R >> endobj\n\
                 6 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                cmap.len(),
                String::from_utf8_lossy(cmap)
            )
            .as_bytes(),
        );
        data.extend_from_slice(b"%%EOF\n");
        let result = extract(&data, "font.pdf").unwrap();
        assert!(result.text.contains("ΩB"), "{}", result.text);
        assert!(result.text.contains("Ω B"), "{}", result.text);
    }

    #[test]
    fn rejects_non_pdf_and_flags_scanned_pages() {
        assert!(extract(b"not a pdf", "x.pdf").is_err());
        let data = pdf_with("");
        let result = extract(&data, "scan.pdf").unwrap();
        assert!(result.text.contains("NEEDS OCR"), "{}", result.text);
        assert_eq!(result.empty_pages, 1);
    }

    fn png_up_encoded(data: &[u8], columns: usize) -> Vec<u8> {
        let columns = columns.max(1);
        let mut previous = vec![0u8; columns];
        let mut out = Vec::new();
        for chunk in data.chunks(columns) {
            let mut row = chunk.to_vec();
            row.resize(columns, 0);
            out.push(2);
            for index in 0..columns {
                out.push(row[index].wrapping_sub(previous[index]));
            }
            previous = row;
        }
        out
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn decodes_png_predictor_streams() {
        let content = b"BT /F1 12 Tf 72 720 Td (Predictor layout text) Tj ET";
        let encoded = png_up_encoded(content, 8);
        let compressed = zlib_compress(&encoded);
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(b"3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n");
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 8 >> >> stream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        data.extend_from_slice(&compressed);
        data.extend_from_slice(b"\nendstream endobj\n%%EOF\n");
        let result = extract(&data, "predictor.pdf").unwrap();
        assert!(
            result.text.contains("Predictor layout text"),
            "{}",
            result.text
        );
    }

    #[test]
    fn expands_predictor_encoded_object_streams() {
        let catalog = b"<< /Type /Catalog /Pages 2 0 R >>";
        let pages = b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
        let page = b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>";
        let header = format!(
            "1 0 2 {} 3 {} ",
            catalog.len() + 1,
            catalog.len() + pages.len() + 2
        );
        let mut payload = header.into_bytes();
        payload.extend_from_slice(catalog);
        payload.push(b'\n');
        payload.extend_from_slice(pages);
        payload.push(b'\n');
        payload.extend_from_slice(page);
        let first = payload.len() - catalog.len() - 1 - pages.len() - 1 - page.len();
        let encoded = png_up_encoded(&payload, 16);
        let compressed = zlib_compress(&encoded);
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.5\n");
        data.extend_from_slice(
            format!(
                "5 0 obj << /Type /ObjStm /N 3 /First {first} /Length {} /Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 16 >> >> stream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        data.extend_from_slice(&compressed);
        data.extend_from_slice(b"\nendstream endobj\n");
        let content = b"BT /F1 12 Tf 72 720 Td (Object stream text) Tj ET";
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n%%EOF\n",
                content.len(),
                String::from_utf8_lossy(content)
            )
            .as_bytes(),
        );
        let result = extract(&data, "objstm.pdf").unwrap();
        assert!(
            result.text.contains("Object stream text"),
            "{}",
            result.text
        );
    }

    #[test]
    fn reconstructs_positioned_table_rows_as_markdown() {
        let content = "BT /F1 10 Tf \
            1 0 0 1 72 720 Tm (Name) Tj \
            1 0 0 1 200 720 Tm (Score) Tj \
            1 0 0 1 320 720 Tm (Grade) Tj \
            1 0 0 1 72 700 Tm (Alice) Tj \
            1 0 0 1 200 700 Tm (95) Tj \
            1 0 0 1 320 700 Tm (A) Tj \
            1 0 0 1 72 680 Tm (Bob) Tj \
            1 0 0 1 200 680 Tm (88) Tj \
            1 0 0 1 320 680 Tm (B) Tj ET";
        let data = pdf_with(content);
        let result = extract(&data, "table.pdf").unwrap();
        assert!(
            result.text.contains("| Name | Score | Grade |"),
            "{}",
            result.text
        );
        assert!(
            result.text.contains("| --- | --- | --- |"),
            "{}",
            result.text
        );
        assert!(
            result.text.contains("| Alice | 95 | A |"),
            "{}",
            result.text
        );
        assert!(result.text.contains("| Bob | 88 | B |"), "{}", result.text);
        assert_eq!(result.tables, 1);
    }

    #[test]
    fn renders_form_xobjects_and_image_placeholders() {
        let form_content = b"BT /F2 12 Tf 72 700 Td (Inside form) Tj ET";
        let page_content = b"BT /F1 12 Tf 72 720 Td (Before) Tj ET q /Fm1 Do Q q /Im1 Do Q";
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(
            b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 5 0 R /Im1 6 0 R >> >> /Contents 4 0 R >> endobj\n",
        );
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                page_content.len(),
                String::from_utf8_lossy(page_content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            format!(
                "5 0 obj << /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << /Font << /F2 7 0 R >> >> /Length {} >> stream\n{}\nendstream endobj\n",
                form_content.len(),
                String::from_utf8_lossy(form_content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            b"6 0 obj << /Type /XObject /Subtype /Image /Width 320 /Height 240 /Length 0 >> stream\n\nendstream endobj\n",
        );
        data.extend_from_slice(b"%%EOF\n");
        let result = extract(&data, "form.pdf").unwrap();
        assert!(result.text.contains("Before"), "{}", result.text);
        assert!(result.text.contains("Inside form"), "{}", result.text);
        assert!(result.text.contains("[Image: 320x240]"), "{}", result.text);
        assert_eq!(result.images, 1);
    }

    #[test]
    fn image_only_pages_still_flag_ocr_and_keep_placeholder() {
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(
            b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Im1 6 0 R >> >> /Contents 4 0 R >> endobj\n",
        );
        let page_content = b"q /Im1 Do Q";
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                page_content.len(),
                String::from_utf8_lossy(page_content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            b"6 0 obj << /Type /XObject /Subtype /Image /Width 10 /Height 20 /Length 0 >> stream\n\nendstream endobj\n%%EOF\n",
        );
        let result = extract(&data, "scan.pdf").unwrap();
        assert!(result.text.contains("NEEDS OCR"), "{}", result.text);
        assert!(result.text.contains("[Image: 10x20]"), "{}", result.text);
        assert_eq!(result.empty_pages, 1);
        assert_eq!(result.images, 1);
    }

    #[test]
    fn resolves_named_usecmap_and_dict_usecmap_for_to_unicode_fonts() {
        // F1 uses the operator form `/Base usecmap`; F2 uses the stream-dict `/UseCMap /Base`.
        let base_cmap = b"begincmap\n1 begincodespacerange <00> <ff> endcodespacerange\n1 beginbfchar <41> <0041> endbfchar\nendcmap\n";
        let operator_cmap =
            b"begincmap\n/Base usecmap\n1 beginbfchar <42> <0042> endbfchar\nendcmap\n";
        let dict_cmap = b"begincmap\n1 beginbfchar <43> <0043> endbfchar\nendcmap\n";
        let content = b"BT /F1 12 Tf (AB) Tj /F2 12 Tf (C) Tj ET";
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(
            b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R /F2 8 0 R >> >> /Contents 4 0 R >> endobj\n",
        );
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                content.len(),
                String::from_utf8_lossy(content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            b"5 0 obj << /Type /Font /Subtype /Type0 /ToUnicode 6 0 R >> endobj\n",
        );
        data.extend_from_slice(
            format!(
                "6 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                operator_cmap.len(),
                String::from_utf8_lossy(operator_cmap)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            format!(
                "7 0 obj << /Type /CMap /CMapName /Base /Length {} >> stream\n{}\nendstream endobj\n",
                base_cmap.len(),
                String::from_utf8_lossy(base_cmap)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            b"8 0 obj << /Type /Font /Subtype /Type0 /ToUnicode 9 0 R >> endobj\n",
        );
        data.extend_from_slice(
            format!(
                "9 0 obj << /Type /CMap /CMapName /Current /UseCMap /Base /Length {} >> stream\n{}\nendstream endobj\n",
                dict_cmap.len(),
                String::from_utf8_lossy(dict_cmap)
            )
            .as_bytes(),
        );
        data.extend_from_slice(b"%%EOF\n");
        let result = extract(&data, "usecmap.pdf").unwrap();
        assert!(result.text.contains("ABC"), "{}", result.text);
    }

    #[test]
    fn form_xobject_cycle_and_depth_caps_are_counted_as_diagnostics() {
        let page_content = b"q /Fm1 Do Q";
        let form1 = b"BT (Cycle one) Tj ET q /Fm1 Do Q";
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        data.extend_from_slice(
            b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 5 0 R >> >> /Contents 4 0 R >> endobj\n",
        );
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                page_content.len(),
                String::from_utf8_lossy(page_content)
            )
            .as_bytes(),
        );
        data.extend_from_slice(
            format!(
                "5 0 obj << /Type /XObject /Subtype /Form /Resources << /XObject << /Fm1 5 0 R >> >> /Length {} >> stream\n{}\nendstream endobj\n%%EOF\n",
                form1.len(),
                String::from_utf8_lossy(form1)
            )
            .as_bytes(),
        );
        let result = extract(&data, "cycle.pdf").unwrap();
        assert!(result.text.contains("Cycle one"), "{}", result.text);
        assert_eq!(result.form_cycle_skips, 1);
        assert!(result.form_depth_limit_hits + result.form_invocation_limit_hits <= 1);

        // Nine nested forms: invocation depth 8 is the cap, so the ninth reference is counted.
        let mut nested = Vec::new();
        nested.extend_from_slice(b"%PDF-1.4\n");
        nested.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        nested.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
        nested.extend_from_slice(
            b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 5 0 R >> >> /Contents 4 0 R >> endobj\n",
        );
        let root_content = b"q /F1 Do Q";
        nested.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                root_content.len(),
                String::from_utf8_lossy(root_content)
            )
            .as_bytes(),
        );
        for level in 1..=9u32 {
            let object_number = 4 + level;
            let next_ref = if level < 9 {
                format!("/XObject << /F{} {} 0 R >>", level + 1, object_number + 1)
            } else {
                String::new()
            };
            let content = format!("BT (Depth {level}) Tj ET q /F{} Do Q", (level % 9) + 1);
            nested.extend_from_slice(
                format!(
                    "{} 0 obj << /Type /XObject /Subtype /Form /Resources << {} >> /Length {} >> stream\n{}\nendstream endobj\n",
                    object_number,
                    next_ref,
                    content.len(),
                    content
                )
                .as_bytes(),
            );
        }
        nested.extend_from_slice(b"%%EOF\n");
        let result = extract(&nested, "depth.pdf").unwrap();
        assert!(result.form_depth_limit_hits >= 1, "{:?}", result.text);
        assert!(result.text.contains("Depth 1"), "{}", result.text);
    }

    #[test]
    fn multi_page_table_continuations_merge_matching_headers() {
        let page_content = |rows: &str| -> String {
            format!(
                "BT /F1 10 Tf 1 0 0 1 72 720 Tm (Name) Tj 1 0 0 1 200 720 Tm (Score) Tj {rows} ET"
            )
        };
        let first = page_content("1 0 0 1 72 700 Tm (Alice) Tj 1 0 0 1 200 700 Tm (95) Tj");
        let second = page_content("1 0 0 1 72 700 Tm (Bob) Tj 1 0 0 1 200 700 Tm (88) Tj");
        let mut data = Vec::new();
        data.extend_from_slice(b"%PDF-1.4\n");
        data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
        data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >> endobj\n");
        data.extend_from_slice(b"3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n");
        data.extend_from_slice(
            format!(
                "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
                first.len(),
                first
            )
            .as_bytes(),
        );
        data.extend_from_slice(b"5 0 obj << /Type /Page /Parent 2 0 R /Contents 6 0 R >> endobj\n");
        data.extend_from_slice(
            format!(
                "6 0 obj << /Length {} >> stream\n{}\nendstream endobj\n%%EOF\n",
                second.len(),
                second
            )
            .as_bytes(),
        );
        let result = extract(&data, "continued.pdf").unwrap();
        assert_eq!(
            result.text.matches("| Name | Score |").count(),
            1,
            "{}",
            result.text
        );
        assert!(result.text.contains("| Alice | 95 |"), "{}", result.text);
        assert!(result.text.contains("| Bob | 88 |"), "{}", result.text);
        assert_eq!(result.table_continuations, 1);
        assert_eq!(result.tables, 2);
    }
}
