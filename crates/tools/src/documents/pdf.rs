//! Pure-Rust PDF text-layer extraction.
//!
//! The parser is deliberately bounded and tolerant: object scan + object
//! streams, page tree traversal, Flate/ASCIIHex/ASCII85/RunLength stream
//! filters, font `ToUnicode` CMaps, simple content-stream text operators,
//! scanned-page coverage warnings, and page/output caps. It performs no
//! network or process access.

use std::collections::{BTreeMap, BTreeSet};

use flate2::read::ZlibDecoder;
use std::io::Read;

use super::{ExtractionError, comma_number, extraction_error, shell_quote};

const MAX_PDF_PAGES: usize = 2_000;
const MAX_PDF_OUTPUT_CHARS: usize = 8 * 1024 * 1024;
const MAX_DECODED_STREAM_BYTES: usize = 32 * 1024 * 1024;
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
    pub truncated: bool,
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
                    if let Some(first_u32) = u32::try_from(first_number).ok() {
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
        if objects.len() > 200_000 {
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
        let count = dict.get("N").and_then(Value::as_number).unwrap_or(0.0) as usize;
        let first = dict.get("First").and_then(Value::as_number).unwrap_or(0.0) as usize;
        if first > decoded.len() || count > 100_000 {
            continue;
        }
        let header = String::from_utf8_lossy(&decoded[..first]);
        let numbers: Vec<usize> = header
            .split_whitespace()
            .filter_map(|token| token.parse().ok())
            .collect();
        for pair in numbers.chunks_exact(2).take(count) {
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

fn ascii85_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
    let mut count = 0usize;
    for &byte in data {
        if is_whitespace(byte) {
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
            for shift in [24, 16, 8, 0] {
                out.push((value >> shift) as u8);
            }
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
        for shift in [24, 16, 8, 0].into_iter().take(original - 1) {
            out.push((value >> shift) as u8);
        }
    }
    out
}

fn run_length_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < data.len() {
        let length = data[index];
        index += 1;
        if length == 128 {
            break;
        }
        if length < 128 {
            let count = length as usize + 1;
            let end = (index + count).min(data.len());
            out.extend_from_slice(&data[index..end]);
            index = end;
        } else {
            let count = 257 - length as usize;
            let Some(&byte) = data.get(index) else {
                break;
            };
            index += 1;
            out.extend(std::iter::repeat_n(byte, count));
        }
    }
    out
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
    let mut current = raw.clone();
    for filter in filters {
        match filter.as_str() {
            "FlateDecode" | "Fl" => {
                let mut decoder = ZlibDecoder::new(current.as_slice());
                let mut decoded = Vec::new();
                let mut limited = (&mut decoder).take(MAX_DECODED_STREAM_BYTES as u64 + 1);
                limited.read_to_end(&mut decoded).ok()?;
                if decoded.len() > MAX_DECODED_STREAM_BYTES {
                    decoded.truncate(MAX_DECODED_STREAM_BYTES);
                }
                current = decoded;
            }
            "ASCIIHexDecode" | "AHx" => {
                let end = current
                    .iter()
                    .position(|byte| *byte == b'>')
                    .unwrap_or(current.len());
                current = decode_hex(&current[..end]);
            }
            "ASCII85Decode" | "A85" => current = ascii85_decode(&current),
            "RunLengthDecode" | "RL" => current = run_length_decode(&current),
            _ => return None,
        }
    }
    Some(current)
}

fn decode_utf16be(bytes: &[u8]) -> String {
    if bytes.len() < 2 {
        return String::new();
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect();
    char::decode_utf16(units)
        .map(|character| character.unwrap_or('\u{fffd}'))
        .collect()
}

#[derive(Default)]
struct CMap {
    map: BTreeMap<Vec<u8>, String>,
    lengths: Vec<usize>,
}

fn parse_cmap(data: &[u8]) -> CMap {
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
                    if let (Some(src), Some(dst)) = (src, dst) {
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
                    if let Some(start) = parse_hex_token(&tokens[index]) {
                        if !cmap.lengths.contains(&start.len()) {
                            cmap.lengths.push(start.len());
                        }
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
        lengths.insert(length);
    }
    cmap.lengths = lengths.into_iter().rev().collect();
    cmap
}

fn tokenize_cmap(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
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

fn increment_bytes(bytes: &mut Vec<u8>) {
    for byte in bytes.iter_mut().rev() {
        if *byte == 0xff {
            *byte = 0;
        } else {
            *byte += 1;
            return;
        }
    }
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
        for pair in bytes.chunks_exact(2) {
            let value = u16::from_be_bytes([pair[0], pair[1]]);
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
            let fallback = if two_byte { 2 } else { 1 };
            let end = (index + fallback).min(bytes.len());
            out.push_str(&default_decode(&bytes[index..end], two_byte));
            index = end;
        }
        return out;
    }
    default_decode(bytes, two_byte)
}

struct FontDecoder {
    cmap: Option<CMap>,
    two_byte: bool,
}

impl FontDecoder {
    fn decode(&self, bytes: &[u8]) -> String {
        decode_text(bytes, self.cmap.as_ref(), self.two_byte)
    }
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
    for (name, value) in font_dict {
        let Some(font) = resolve_dict(objects, value) else {
            continue;
        };
        let two_byte = font
            .get("Subtype")
            .and_then(|value| resolve(objects, value))
            .and_then(Value::as_name)
            == Some("Type0");
        let cmap = font
            .get("ToUnicode")
            .and_then(|value| match resolve(objects, value) {
                Some(Value::Ref(number)) => objects.get(number),
                _ => None,
            })
            .and_then(|object| decode_stream(objects, object))
            .map(|data| parse_cmap(&data));
        fonts.insert(name.clone(), FontDecoder { cmap, two_byte });
    }
    fonts
}

#[derive(Clone, Debug)]
enum ContentToken {
    Number(f64),
    String(Vec<u8>),
    Name(String),
    Array(Vec<ContentToken>),
    Operator(String),
}

struct ContentParser<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> ContentParser<'a> {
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

    fn next_token(&mut self, depth: usize) -> Option<ContentToken> {
        if depth > MAX_PDF_DEPTH {
            return None;
        }
        self.skip_ws();
        let byte = *self.data.get(self.position)?;
        match byte {
            b'(' => {
                let mut parser = PdfParser::new(self.data, self.position);
                let value = parser.parse_literal_string()?;
                self.position = parser.position;
                match value {
                    Value::String(bytes) => Some(ContentToken::String(bytes)),
                    _ => None,
                }
            }
            b'<' if self.data.get(self.position..self.position + 2) == Some(b"<<") => {
                // Inline dictionary operand: skip it as an operator-less value.
                self.position += 2;
                let mut depth_guard = 1usize;
                while self.position < self.data.len() && depth_guard > 0 {
                    if self.data[self.position..].starts_with(b"<<") {
                        depth_guard += 1;
                        self.position += 2;
                    } else if self.data[self.position..].starts_with(b">>") {
                        depth_guard -= 1;
                        self.position += 2;
                    } else {
                        self.position += 1;
                    }
                }
                Some(ContentToken::Array(Vec::new()))
            }
            b'<' => {
                self.position += 1;
                let start = self.position;
                while let Some(&next) = self.data.get(self.position) {
                    self.position += 1;
                    if next == b'>' {
                        return Some(ContentToken::String(decode_hex(
                            &self.data[start..self.position - 1],
                        )));
                    }
                }
                Some(ContentToken::String(decode_hex(
                    &self.data[start..self.position],
                )))
            }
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
                            items.push(self.next_token(depth + 1)?);
                        }
                    }
                }
                Some(ContentToken::Array(items))
            }
            b'/' => {
                self.position += 1;
                let start = self.position;
                while let Some(&next) = self.data.get(self.position) {
                    if is_whitespace(next) || is_delimiter(next) {
                        break;
                    }
                    self.position += 1;
                }
                Some(ContentToken::Name(decode_name(
                    &self.data[start..self.position],
                )))
            }
            b']' | b')' | b'>' | b'{' | b'}' => {
                self.position += 1;
                Some(ContentToken::Operator((byte as char).to_string()))
            }
            _ => {
                let start = self.position;
                while let Some(&next) = self.data.get(self.position) {
                    if is_whitespace(next) || is_delimiter(next) {
                        break;
                    }
                    self.position += 1;
                }
                if start == self.position {
                    self.position += 1;
                    return None;
                }
                let token = std::str::from_utf8(&self.data[start..self.position]).ok()?;
                if let Ok(number) = token.parse::<f64>() {
                    return Some(ContentToken::Number(number));
                }
                Some(ContentToken::Operator(token.to_owned()))
            }
        }
    }
}

struct PageTextBuilder {
    text: String,
    chars: usize,
    current_font: String,
    line_y: Option<f64>,
    line_x: Option<f64>,
    has_text: bool,
}

impl PageTextBuilder {
    fn new() -> Self {
        Self {
            text: String::new(),
            chars: 0,
            current_font: String::new(),
            line_y: None,
            line_x: None,
            has_text: false,
        }
    }

    fn push_str(&mut self, value: &str, max_remaining: usize) {
        if self.chars >= max_remaining {
            return;
        }
        let available = max_remaining - self.chars;
        let mut count = 0usize;
        for character in value.chars() {
            if count >= available {
                break;
            }
            self.text.push(character);
            count += 1;
        }
        self.chars += count;
    }

    fn newline(&mut self, max_remaining: usize) {
        if self.has_text && !self.text.ends_with('\n') {
            self.push_str("\n", max_remaining);
        }
    }

    fn space(&mut self, max_remaining: usize) {
        if self.has_text && !self.text.is_empty() && !self.text.ends_with([' ', '\n', '\t']) {
            self.push_str(" ", max_remaining);
        }
    }

    fn show(&mut self, bytes: &[u8], fonts: &BTreeMap<String, FontDecoder>, max_remaining: usize) {
        let decoder = fonts.get(&self.current_font);
        let decoded = match decoder {
            Some(decoder) => decoder.decode(bytes),
            None => default_decode(bytes, false),
        };
        if decoded.is_empty() {
            return;
        }
        self.push_str(&decoded, max_remaining);
        self.has_text = true;
    }

    fn into_text(mut self) -> String {
        while self.text.ends_with([' ', '\n', '\t']) {
            self.text.pop();
        }
        self.text
    }
}

fn extract_content_text(
    content: &[u8],
    fonts: &BTreeMap<String, FontDecoder>,
    max_remaining: usize,
) -> String {
    let mut parser = ContentParser {
        data: content,
        position: 0,
    };
    let mut operands: Vec<ContentToken> = Vec::new();
    let mut builder = PageTextBuilder::new();
    while let Some(token) = parser.next_token(0) {
        match token {
            ContentToken::Operator(operator) => {
                match operator.as_str() {
                    "BT" => {
                        builder.line_y = None;
                        builder.line_x = None;
                    }
                    "ET" => {
                        if builder.has_text && !builder.text.ends_with('\n') {
                            builder.push_str("\n", max_remaining);
                        }
                    }
                    "Tf" => {
                        if let Some(ContentToken::Name(name)) = operands
                            .iter()
                            .rev()
                            .find(|operand| matches!(operand, ContentToken::Name(_)))
                        {
                            builder.current_font = name.clone();
                        }
                    }
                    "Tj" | "'" | "\"" => {
                        if operator == "'" || operator == "\"" {
                            builder.newline(max_remaining);
                        }
                        if let Some(ContentToken::String(bytes)) = operands
                            .iter()
                            .rev()
                            .find(|operand| matches!(operand, ContentToken::String(_)))
                        {
                            builder.show(bytes, fonts, max_remaining);
                        }
                    }
                    "TJ" => {
                        if let Some(ContentToken::Array(items)) = operands.last() {
                            for item in items {
                                match item {
                                    ContentToken::String(bytes) => {
                                        builder.show(bytes, fonts, max_remaining);
                                    }
                                    ContentToken::Number(offset) if *offset <= -150.0 => {
                                        builder.space(max_remaining);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "Td" | "TD" => {
                        let numbers: Vec<f64> = operands
                            .iter()
                            .filter_map(|operand| match operand {
                                ContentToken::Number(value) => Some(*value),
                                _ => None,
                            })
                            .collect();
                        if numbers.len() >= 2 {
                            let tx = numbers[numbers.len() - 2];
                            let ty = numbers[numbers.len() - 1];
                            if ty.abs() > 0.5 {
                                builder.newline(max_remaining);
                            } else if tx > 1.0 {
                                builder.space(max_remaining);
                            }
                            builder.line_y = Some(ty);
                            builder.line_x = Some(tx);
                        }
                    }
                    "Tm" => {
                        let numbers: Vec<f64> = operands
                            .iter()
                            .filter_map(|operand| match operand {
                                ContentToken::Number(value) => Some(*value),
                                _ => None,
                            })
                            .collect();
                        if numbers.len() >= 6 {
                            let x = numbers[numbers.len() - 2];
                            let y = numbers[numbers.len() - 1];
                            let new_line = builder
                                .line_y
                                .is_some_and(|previous| (previous - y).abs() > 0.5);
                            if new_line {
                                builder.newline(max_remaining);
                            } else if builder.line_x.is_some_and(|previous| x - previous > 1.0) {
                                builder.space(max_remaining);
                            }
                            builder.line_x = Some(x);
                            builder.line_y = Some(y);
                        }
                    }
                    "T*" => builder.newline(max_remaining),
                    "BI" => {
                        // Skip inline image data through the EI marker.
                        if let Some(id) = find_token(&parser.data, b"ID", parser.position) {
                            let mut cursor = (id + 2).min(parser.data.len());
                            if let Some(ei) = find_token(&parser.data, b"EI", cursor) {
                                cursor = ei + 2;
                            } else {
                                cursor = parser.data.len();
                            }
                            parser.position = cursor;
                        }
                    }
                    _ => {}
                }
                operands.clear();
            }
            other => operands.push(other),
        }
    }
    builder.into_text()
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
    let resources = dict
        .get("Resources")
        .or_else(|| inherited_resources)
        .cloned();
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
                let snippet: String = texts[previous]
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

fn coverage_note(display_path: &str, texts: &[String]) -> (String, usize) {
    if texts.len() < 2 {
        let blank = texts.iter().filter(|text| text.trim().is_empty()).count();
        return (String::new(), blank);
    }
    let counts: Vec<usize> = texts
        .iter()
        .map(|text| text.trim().chars().count())
        .collect();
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
        gap_map(&counts, texts, &empty)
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
    let mut page_texts = Vec::new();
    let mut used_chars = 0usize;
    let mut output_truncated = false;
    for page in &pages {
        if used_chars >= MAX_PDF_OUTPUT_CHARS {
            output_truncated = true;
            break;
        }
        let fonts = parse_page_fonts(&objects, page.resources.as_ref());
        let content = page_contents(&objects, page.contents.as_ref());
        let remaining = MAX_PDF_OUTPUT_CHARS.saturating_sub(used_chars);
        let text = extract_content_text(&content, &fonts, remaining);
        used_chars = used_chars.saturating_add(text.chars().count());
        page_texts.push(text);
    }
    if page_texts.is_empty() {
        return Err(extraction_error("PDF contains no extractable text"));
    }
    let extracted_pages = page_texts.len();
    let total_pages = total_pages.max(extracted_pages);
    let truncated = output_truncated || total_pages > extracted_pages;
    let (note, empty_pages) = coverage_note(display_path, &page_texts);
    let all_empty = page_texts.iter().all(|text| text.trim().is_empty());
    if all_empty {
        let page_list = if extracted_pages == 1 {
            "1".to_owned()
        } else {
            format!("1-{extracted_pages}")
        };
        let quoted = shell_quote(display_path);
        let warning = format!(
            "[NEEDS OCR: pages {page_list} of this PDF are scanned images with no text layer — their content is MISSING below. \
If the missing pages matter: render just those pages with `pdftoppm -jpeg -r 150 -f <first> -l <last> {quoted} $TMPDIR/page` \
and inspect via vision_analyze, or check whether an OCR skill is available (skills_list).]\n"
        );
        return Ok(PdfExtraction {
            text: warning,
            pages: total_pages,
            empty_pages,
            truncated,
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
    let mut body = String::new();
    for page in &page_texts {
        let trimmed = page.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(trimmed);
    }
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
        truncated,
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
        let cmap = b"begincmap\n1 begincodespacerange <00> <ff> endcodespacerange\n2 beginbfchar <41> <0041> <42> <0042> endbfchar\nendcmap\n";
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
        assert!(result.text.contains("AB"), "{}", result.text);
    }

    #[test]
    fn rejects_non_pdf_and_flags_scanned_pages() {
        assert!(extract(b"not a pdf", "x.pdf").is_err());
        let data = pdf_with("");
        let result = extract(&data, "scan.pdf").unwrap();
        assert!(result.text.contains("NEEDS OCR"), "{}", result.text);
        assert_eq!(result.empty_pages, 1);
    }
}
