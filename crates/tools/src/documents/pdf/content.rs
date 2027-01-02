//! PDF content-stream interpreter: text operators with real positioning,
//! layout-aware span collection, form XObject recursion, and bounded image
//! placeholders. Never performs network or process access.

use std::collections::{BTreeMap, BTreeSet};

use super::layout::{PositionedRun, RunKind, approximate_width, layout_page};
use super::{
    FontDecoder, MAX_PDF_DEPTH, PdfObject, Value, decode_hex, decode_name, is_delimiter,
    is_whitespace, parse_page_fonts, resolve, resolve_dict,
};

const MAX_CONTENT_TOKENS: usize = 1_000_000;
const MAX_FORM_DEPTH: usize = 8;
const MAX_FORM_INVOCATIONS: usize = 64;
const MAX_COLLECTED_RUNS: usize = 200_000;

pub(super) struct PageExtraction {
    pub text: String,
    pub text_chars: usize,
    pub images: usize,
    pub tables: usize,
    pub truncated: bool,
    pub form_depth_limit_hits: usize,
    pub form_invocation_limit_hits: usize,
    pub form_cycle_skips: usize,
    pub form_decode_failures: usize,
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
                let mut parser = super::PdfParser::new(self.data, self.position);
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

#[derive(Clone, Copy, Debug)]
struct Transform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Transform {
    fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    fn from_values(values: &[f64]) -> Option<Self> {
        if values.len() < 6 {
            return None;
        }
        let values = &values[values.len() - 6..];
        Some(Self {
            a: values[0],
            b: values[1],
            c: values[2],
            d: values[3],
            e: values[4],
            f: values[5],
        })
    }

    fn compose(self, other: &Self) -> Self {
        Self {
            a: self.a * other.a + self.c * other.b,
            b: self.b * other.a + self.d * other.b,
            c: self.a * other.c + self.c * other.d,
            d: self.b * other.c + self.d * other.d,
            e: self.a * other.e + self.c * other.f + self.e,
            f: self.b * other.e + self.d * other.f + self.f,
        }
    }

    fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    fn scale(&self) -> f64 {
        let scale = (self.a.abs() + self.d.abs()) / 2.0;
        if scale.is_finite() && scale > 0.01 {
            scale.clamp(0.05, 64.0)
        } else {
            1.0
        }
    }
}

struct TextState {
    font: String,
    font_size: f64,
    leading: f64,
    line_x: f64,
    line_y: f64,
    text_x: f64,
    text_y: f64,
    last_positioned_y: Option<f64>,
    newline_before: bool,
    explicit_position: bool,
    had_text: bool,
}

impl TextState {
    fn new() -> Self {
        Self {
            font: String::new(),
            font_size: 12.0,
            leading: 0.0,
            line_x: 0.0,
            line_y: 0.0,
            text_x: 0.0,
            text_y: 0.0,
            last_positioned_y: None,
            newline_before: false,
            explicit_position: false,
            had_text: false,
        }
    }

    fn next_line(&mut self) {
        let step = if self.leading > 0.0 {
            self.leading
        } else {
            self.font_size.max(1.0) * 1.2
        };
        self.line_y -= step;
        self.text_x = self.line_x;
        self.text_y = self.line_y;
        self.newline_before = true;
        self.explicit_position = true;
        self.last_positioned_y = Some(self.line_y);
    }
}

struct PageCollector {
    runs: Vec<PositionedRun>,
    order: usize,
    images: usize,
    truncated: bool,
}

impl PageCollector {
    fn new() -> Self {
        Self {
            runs: Vec::new(),
            order: 0,
            images: 0,
            truncated: false,
        }
    }

    fn push(
        &mut self,
        x: f64,
        y: f64,
        font_size: f64,
        text: String,
        kind: RunKind,
        newline_before: bool,
    ) {
        if text.is_empty() {
            return;
        }
        if self.runs.len() >= MAX_COLLECTED_RUNS {
            self.truncated = true;
            return;
        }
        self.runs.push(PositionedRun {
            x,
            y,
            font_size,
            text,
            kind,
            order: self.order,
            newline_before,
        });
        self.order += 1;
    }

    fn append_space(&mut self) {
        if let Some(run) = self.runs.last_mut()
            && run.kind == RunKind::Text
            && !run.text.ends_with([' ', '\t', '\n'])
        {
            run.text.push(' ');
        }
    }
}

struct FormContext {
    invocations: usize,
    active: BTreeSet<u32>,
    depth_limit_hits: usize,
    invocation_limit_hits: usize,
    cycle_skips: usize,
    decode_failures: usize,
}

fn find_keyword_token(data: &[u8], token: &[u8], from: usize) -> Option<usize> {
    if from >= data.len() || token.is_empty() {
        return None;
    }
    let slice = &data[from..];
    let mut index = 0usize;
    while index + token.len() <= slice.len() {
        if &slice[index..index + token.len()] == token {
            let before_ok =
                index == 0 || is_whitespace(slice[index - 1]) || is_delimiter(slice[index - 1]);
            let after = index + token.len();
            let after_ok =
                after >= slice.len() || is_whitespace(slice[after]) || is_delimiter(slice[after]);
            if before_ok && after_ok {
                return Some(from + index);
            }
        }
        index += 1;
    }
    None
}

fn numbers(operands: &[ContentToken]) -> Vec<f64> {
    operands
        .iter()
        .filter_map(|operand| match operand {
            ContentToken::Number(value) => Some(*value),
            _ => None,
        })
        .collect()
}

fn last_string(operands: &[ContentToken]) -> Option<&[u8]> {
    operands.iter().rev().find_map(|operand| match operand {
        ContentToken::String(bytes) => Some(bytes.as_slice()),
        _ => None,
    })
}

fn last_name(operands: &[ContentToken]) -> Option<&str> {
    operands.iter().rev().find_map(|operand| match operand {
        ContentToken::Name(name) => Some(name.as_str()),
        _ => None,
    })
}

#[allow(clippy::too_many_arguments)]
fn show_text(
    bytes: &[u8],
    state: &mut TextState,
    fonts: &BTreeMap<String, FontDecoder>,
    ctm: &Transform,
    collector: &mut PageCollector,
    newline_before: bool,
) {
    let decoded = match fonts.get(&state.font) {
        Some(decoder) => decoder.decode(bytes),
        None => super::cmap::default_decode_bytes(bytes, false),
    };
    if decoded.is_empty() {
        return;
    }
    let (x, y) = ctm.apply(state.text_x, state.text_y);
    let font_size = state.font_size * ctm.scale();
    collector.push(
        x,
        y,
        font_size,
        decoded.clone(),
        RunKind::Text,
        newline_before,
    );
    state.had_text = true;
    state.text_x += approximate_width(&decoded, state.font_size);
}

fn parse_form_matrix(value: Option<&Value>, objects: &BTreeMap<u32, PdfObject>) -> Transform {
    let Some(resolved) = value.and_then(|value| resolve(objects, value)) else {
        return Transform::identity();
    };
    let Some(items) = resolved.as_array() else {
        return Transform::identity();
    };
    let values: Vec<f64> = items
        .iter()
        .filter_map(|item| resolve(objects, item).and_then(|value| value.as_number()))
        .collect();
    Transform::from_values(&values).unwrap_or_else(Transform::identity)
}

#[allow(clippy::too_many_arguments)]
fn interpret_stream(
    content: &[u8],
    fonts: &BTreeMap<String, FontDecoder>,
    resources: Option<&Value>,
    objects: &BTreeMap<u32, PdfObject>,
    transform: Transform,
    depth: usize,
    collector: &mut PageCollector,
    form_ctx: &mut FormContext,
) {
    let mut parser = ContentParser {
        data: content,
        position: 0,
    };
    let mut operands: Vec<ContentToken> = Vec::new();
    let mut state = TextState::new();
    let mut ctm = transform;
    let mut graphics_stack: Vec<Transform> = Vec::new();
    let mut tokens_seen = 0usize;

    while let Some(token) = parser.next_token(0) {
        tokens_seen += 1;
        if tokens_seen > MAX_CONTENT_TOKENS {
            collector.truncated = true;
            break;
        }
        match token {
            ContentToken::Operator(operator) => {
                match operator.as_str() {
                    "q" => graphics_stack.push(ctm),
                    "Q" => {
                        if let Some(previous) = graphics_stack.pop() {
                            ctm = previous;
                        }
                    }
                    "cm" => {
                        let values = numbers(&operands);
                        if let Some(matrix) = Transform::from_values(&values) {
                            ctm = ctm.compose(&matrix);
                        }
                    }
                    "BT" => {
                        state.line_x = 0.0;
                        state.line_y = 0.0;
                        state.text_x = 0.0;
                        state.text_y = 0.0;
                        state.last_positioned_y = None;
                        state.explicit_position = false;
                        state.had_text = false;
                    }
                    "ET" => {
                        if state.had_text && !state.explicit_position {
                            state.newline_before = true;
                        }
                        state.had_text = false;
                    }
                    "Tf" => {
                        if let Some(name) = last_name(&operands) {
                            state.font = name.to_owned();
                        }
                        if let Some(size) = numbers(&operands).last().copied()
                            && size.is_finite()
                            && size > 0.1
                        {
                            state.font_size = size.clamp(0.5, 400.0);
                        }
                    }
                    "TL" => {
                        if let Some(leading) = numbers(&operands).last().copied()
                            && leading.is_finite()
                            && leading > 0.0
                        {
                            state.leading = leading.clamp(0.1, 2000.0);
                        }
                    }
                    "Tj" => {
                        if let Some(bytes) = last_string(&operands) {
                            let newline = std::mem::take(&mut state.newline_before);
                            show_text(bytes, &mut state, fonts, &ctm, collector, newline);
                        }
                    }
                    "'" => {
                        state.next_line();
                        if let Some(bytes) = last_string(&operands) {
                            let newline = std::mem::take(&mut state.newline_before);
                            show_text(bytes, &mut state, fonts, &ctm, collector, newline);
                        }
                    }
                    "\"" => {
                        state.next_line();
                        if let Some(bytes) = last_string(&operands) {
                            let newline = std::mem::take(&mut state.newline_before);
                            show_text(bytes, &mut state, fonts, &ctm, collector, newline);
                        }
                    }
                    "TJ" => {
                        if let Some(ContentToken::Array(items)) = operands
                            .iter()
                            .rev()
                            .find(|operand| matches!(operand, ContentToken::Array(_)))
                        {
                            let mut emitted = false;
                            for item in items {
                                match item {
                                    ContentToken::String(bytes) => {
                                        let newline = if emitted {
                                            false
                                        } else {
                                            std::mem::take(&mut state.newline_before)
                                        };
                                        show_text(
                                            bytes, &mut state, fonts, &ctm, collector, newline,
                                        );
                                        emitted = true;
                                    }
                                    ContentToken::Number(offset) => {
                                        let offset = if offset.is_finite() {
                                            offset.clamp(-100_000.0, 100_000.0)
                                        } else {
                                            0.0
                                        };
                                        state.text_x += (-offset / 1000.0) * state.font_size;
                                        if offset <= -150.0 {
                                            collector.append_space();
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "Td" | "TD" => {
                        let values = numbers(&operands);
                        if values.len() >= 2 {
                            let tx = values[values.len() - 2];
                            let ty = values[values.len() - 1];
                            state.line_x += tx;
                            state.line_y += ty;
                            state.text_x = state.line_x;
                            state.text_y = state.line_y;
                            state.last_positioned_y = Some(state.line_y);
                            state.explicit_position = true;
                            if operator == "TD" && ty != 0.0 {
                                state.leading = (-ty).abs().clamp(0.1, 2000.0);
                            }
                            if ty.abs() > 0.5 {
                                state.newline_before = true;
                            }
                        }
                    }
                    "Tm" => {
                        let values = numbers(&operands);
                        if let Some(matrix) = Transform::from_values(&values) {
                            let new_y = matrix.f;
                            if state
                                .last_positioned_y
                                .is_some_and(|previous| (previous - new_y).abs() > 0.5)
                            {
                                state.newline_before = true;
                            }
                            state.line_x = matrix.e;
                            state.line_y = new_y;
                            state.text_x = matrix.e;
                            state.text_y = new_y;
                            state.last_positioned_y = Some(new_y);
                            state.explicit_position = true;
                        }
                    }
                    "T*" => state.next_line(),
                    "Do" => {
                        if let Some(name) = last_name(&operands) {
                            let xobjects = resources
                                .and_then(|resources| resolve_dict(objects, resources))
                                .and_then(|dict| dict.get("XObject"))
                                .and_then(|value| resolve_dict(objects, value));
                            if let Some(xobject_value) = xobjects.and_then(|dict| dict.get(name)) {
                                let object_number = match xobject_value {
                                    Value::Ref(number) => Some(*number),
                                    _ => None,
                                };
                                if let Some(xobject_dict) = resolve_dict(objects, xobject_value) {
                                    let subtype = xobject_dict
                                        .get("Subtype")
                                        .and_then(|value| resolve(objects, value))
                                        .and_then(|value| value.as_name());
                                    match subtype {
                                        Some("Image") => {
                                            let width = xobject_dict
                                                .get("Width")
                                                .and_then(|value| resolve(objects, value))
                                                .and_then(|value| value.as_number())
                                                .filter(|value| value.is_finite() && *value > 0.0)
                                                .map(|value| value as u64);
                                            let height = xobject_dict
                                                .get("Height")
                                                .and_then(|value| resolve(objects, value))
                                                .and_then(|value| value.as_number())
                                                .filter(|value| value.is_finite() && *value > 0.0)
                                                .map(|value| value as u64);
                                            let placeholder = match (width, height) {
                                                (Some(width), Some(height)) => {
                                                    format!("[Image: {width}x{height}]")
                                                }
                                                _ => "[Image]".to_owned(),
                                            };
                                            let (x, y) = ctm.apply(state.text_x, state.text_y);
                                            let newline = std::mem::take(&mut state.newline_before);
                                            collector.images += 1;
                                            collector.push(
                                                x,
                                                y,
                                                state.font_size * ctm.scale(),
                                                placeholder,
                                                RunKind::Placeholder,
                                                newline,
                                            );
                                        }
                                        Some("Form") => {
                                            let cycle = object_number.is_some_and(|number| {
                                                form_ctx.active.contains(&number)
                                            });
                                            if cycle {
                                                form_ctx.cycle_skips += 1;
                                            } else if depth >= MAX_FORM_DEPTH {
                                                form_ctx.depth_limit_hits += 1;
                                            } else if form_ctx.invocations >= MAX_FORM_INVOCATIONS {
                                                form_ctx.invocation_limit_hits += 1;
                                            } else {
                                                let form_object = object_number
                                                    .and_then(|number| objects.get(&number));
                                                let form_content = form_object.and_then(|object| {
                                                    super::decode_stream(objects, object)
                                                });
                                                if let Some(form_content) = form_content {
                                                    if let Some(number) = object_number {
                                                        form_ctx.active.insert(number);
                                                    }
                                                    form_ctx.invocations += 1;
                                                    let form_resources =
                                                        xobject_dict.get("Resources");
                                                    let effective_resources =
                                                        form_resources.or(resources);
                                                    let mut form_fonts = fonts.clone();
                                                    if let Some(resources) = form_resources {
                                                        for (name, decoder) in parse_page_fonts(
                                                            objects,
                                                            Some(resources),
                                                        ) {
                                                            form_fonts.insert(name, decoder);
                                                        }
                                                    }
                                                    let matrix = parse_form_matrix(
                                                        xobject_dict.get("Matrix"),
                                                        objects,
                                                    );
                                                    let form_transform = ctm.compose(&matrix);
                                                    interpret_stream(
                                                        &form_content,
                                                        &form_fonts,
                                                        effective_resources,
                                                        objects,
                                                        form_transform,
                                                        depth + 1,
                                                        collector,
                                                        form_ctx,
                                                    );
                                                    if let Some(number) = object_number {
                                                        form_ctx.active.remove(&number);
                                                    }
                                                } else {
                                                    form_ctx.decode_failures += 1;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    "BI" => {
                        // Skip inline image data through the EI marker and
                        // record a bounded placeholder instead of binary bytes.
                        let cursor = find_keyword_token(content, b"ID", parser.position)
                            .map(|position| position + 2)
                            .unwrap_or(parser.position);
                        let mut next_cursor = content.len();
                        if let Some(position) = find_keyword_token(content, b"EI", cursor) {
                            next_cursor = position + 2;
                        }
                        parser.position = next_cursor;
                        let (x, y) = ctm.apply(state.text_x, state.text_y);
                        let newline = std::mem::take(&mut state.newline_before);
                        collector.images += 1;
                        collector.push(
                            x,
                            y,
                            state.font_size * ctm.scale(),
                            "[Inline image]".to_owned(),
                            RunKind::Placeholder,
                            newline,
                        );
                    }
                    _ => {}
                }
                operands.clear();
            }
            other => operands.push(other),
        }
    }
}

pub(super) fn extract_page_text(
    content: &[u8],
    objects: &BTreeMap<u32, PdfObject>,
    resources: Option<&Value>,
    max_remaining: usize,
) -> PageExtraction {
    let fonts = parse_page_fonts(objects, resources);
    let mut collector = PageCollector::new();
    let mut form_ctx = FormContext {
        invocations: 0,
        active: BTreeSet::new(),
        depth_limit_hits: 0,
        invocation_limit_hits: 0,
        cycle_skips: 0,
        decode_failures: 0,
    };
    interpret_stream(
        content,
        &fonts,
        resources,
        objects,
        Transform::identity(),
        0,
        &mut collector,
        &mut form_ctx,
    );
    let images = collector.images;
    let layout = layout_page(collector.runs, max_remaining);
    PageExtraction {
        text: layout.text,
        text_chars: layout.text_chars,
        images,
        tables: layout.tables,
        truncated: layout.truncated || collector.truncated,
        form_depth_limit_hits: form_ctx.depth_limit_hits,
        form_invocation_limit_hits: form_ctx.invocation_limit_hits,
        form_cycle_skips: form_ctx.cycle_skips,
        form_decode_failures: form_ctx.decode_failures,
    }
}
