//! Structured document extraction for `read_file`, ported from upstream
//! `tools/read_extract.py` and extended with offline, pure-Rust converters:
//! Jupyter notebooks, DOCX/XLSX/PPTX packages, SQLite schema overviews,
//! PDF text layers, OpenDocument packages, RTF, EPUB and legacy OLE Office
//! documents. External converters are an injectable seam; the default path
//! never performs network access or installs packages. See
//! `docs/parity/DOCUMENT_EXTRACTION_PARITY.md` for the parity ledger.

mod epub;
mod legacy_office;
mod odf;
mod pdf;
mod pptx;
mod rtf;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{Read, Write as _};
use std::sync::LazyLock;

use flate2::read::DeflateDecoder;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

pub const MAX_DOCUMENT_BYTES: usize = 50 * 1024 * 1024;
const MAX_XLSX_ROWS_PER_SHEET: usize = 5_000;
const MAX_XLSX_COLS: usize = 256;
const MAX_NOTEBOOK_OUTPUT_CHARS: usize = 20_000;
const MAX_ZIP_ENTRIES: usize = 4_096;
const MAX_PACKAGE_DECOMPRESSED_BYTES: usize = 256 * 1024 * 1024;
const MAX_XML_DEPTH: usize = 128;
const MAX_XML_ELEMENTS: usize = 4_000_000;
const SQLITE_PREVIEW_ROWS: usize = 5;
const SQLITE_MAX_TABLES: usize = 200;
const SQLITE_CELL_CHARS: usize = 80;
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// Extensions converted in this port without any external dependency.
pub const BUILTIN_DOCUMENT_EXTENSIONS: &[&str] = &[
    ".ipynb", ".docx", ".docm", ".xlsx", ".xlsm", ".pptx", ".pptm", ".ppsx", ".ppsm", ".doc",
    ".xls", ".ppt", ".pps", ".pot", ".odt", ".ods", ".odp", ".rtf", ".epub", ".pdf", ".db",
    ".sqlite", ".sqlite3",
];

/// Legacy/optional formats an injected converter may handle like upstream's anydoc.
pub const ANYDOC_EXTENSIONS: &[&str] = &[
    ".doc", ".docm", ".ppt", ".pps", ".pot", ".pptx", ".pptm", ".ppsx", ".ppsm", ".xls", ".xlsm",
    ".xlsb", ".odt", ".ods", ".odp", ".rtf", ".epub", ".pdf",
];

/// Formats that need an injected converter because no pure-Rust extractor ships here.
pub const CONVERTER_ONLY_EXTENSIONS: &[&str] = &[".xlsb"];

/// Binary document formats whose extraction failures are surfaced to the caller
/// instead of falling through to a raw text read.
const BINARY_DOCUMENT_EXTENSIONS: &[&str] = &[
    ".docx", ".docm", ".xlsx", ".xlsm", ".pptx", ".pptm", ".ppsx", ".ppsm", ".doc", ".xls",
    ".xlsb", ".ppt", ".pps", ".pot", ".odt", ".ods", ".odp", ".rtf", ".epub", ".pdf", ".db",
    ".sqlite", ".sqlite3",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionError(pub String);

impl std::fmt::Display for ExtractionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ExtractionError {}

fn extraction_error(message: impl Into<String>) -> ExtractionError {
    ExtractionError(message.into())
}

/// Offline-safe metadata describing which converter produced extracted text.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConversionMetadata {
    pub format: String,
    pub converter: String,
    pub offline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_pages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tables: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

impl ConversionMetadata {
    fn builtin(format: &str, converter: &str) -> Self {
        Self {
            format: format.trim_start_matches('.').to_owned(),
            converter: converter.to_owned(),
            offline: true,
            pages: None,
            empty_pages: None,
            truncated: None,
            tables: None,
            images: None,
            notices: Vec::new(),
        }
    }
}

/// Result of converting one document: bounded text plus converter metadata.
#[derive(Debug, Clone)]
pub struct ExtractedDocument {
    pub text: String,
    pub metadata: ConversionMetadata,
}

/// Injectable converter seam for optional/legacy formats (upstream `anydoc`).
/// Implementations must be offline-safe to advertise `offline() == true`.
pub trait DocumentConverter: Send + Sync {
    fn name(&self) -> &str;
    fn offline(&self) -> bool {
        true
    }
    fn convert(&self, data: &[u8], path: &str, format: &str) -> Result<String, ExtractionError>;
}

/// Request passed to an injected OCR provider for scanned PDF pages.
#[derive(Clone, Copy, Debug)]
pub struct OcrRequest<'a> {
    pub format: &'a str,
    pub path: &'a str,
    /// 1-based page numbers whose text layer is missing/blank.
    pub pages: &'a [usize],
}

/// Injectable OCR seam for scanned PDF pages (upstream hosted-OCR route). The built-in path never
/// renders pages or calls a network service; callers may inject a local or hosted provider.
pub trait OcrProvider: Send + Sync {
    fn name(&self) -> &str;
    fn offline(&self) -> bool {
        true
    }
    fn recognize(&self, request: &OcrRequest<'_>) -> Result<String, ExtractionError>;
}

/// Optional seams for one extraction request.
#[derive(Clone, Copy, Default)]
pub struct ExtractionOptions<'a> {
    pub converter: Option<&'a dyn DocumentConverter>,
    pub ocr: Option<&'a dyn OcrProvider>,
}

pub fn is_extractable_document(path: &str) -> bool {
    let ext = extension(path);
    BUILTIN_DOCUMENT_EXTENSIONS.contains(&ext.as_str())
}

/// Known documents including converter-only legacy formats, so `read_file`
/// can surface a clear unavailable-converter error instead of a generic
/// binary refusal.
pub fn is_convertible_document(path: &str) -> bool {
    let ext = extension(path);
    is_extractable_document(path) || CONVERTER_ONLY_EXTENSIONS.contains(&ext.as_str())
}

pub fn is_binary_document_path(path: &str) -> bool {
    let ext = extension(path);
    BINARY_DOCUMENT_EXTENSIONS.contains(&ext.as_str())
}

pub fn is_converter_only_document(path: &str) -> bool {
    let ext = extension(path);
    CONVERTER_ONLY_EXTENSIONS.contains(&ext.as_str())
}

fn extension(path: &str) -> String {
    let filename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match filename.rfind('.') {
        Some(index) => filename[index..].to_ascii_lowercase(),
        None => String::new(),
    }
}

pub fn extract_document_bytes(data: &[u8], path: &str) -> Result<String, ExtractionError> {
    extract_document(data, path, None).map(|document| document.text)
}

pub fn extract_document(
    data: &[u8],
    path: &str,
    converter: Option<&dyn DocumentConverter>,
) -> Result<ExtractedDocument, ExtractionError> {
    extract_document_with_options(
        data,
        path,
        ExtractionOptions {
            converter,
            ocr: None,
        },
    )
}

pub fn extract_document_with_options(
    data: &[u8],
    path: &str,
    options: ExtractionOptions<'_>,
) -> Result<ExtractedDocument, ExtractionError> {
    let converter = options.converter;
    let ocr = options.ocr;
    if data.len() > MAX_DOCUMENT_BYTES {
        return Err(extraction_error(format!(
            "Document too large to convert ({} bytes, limit is {})",
            comma_number(data.len()),
            comma_number(MAX_DOCUMENT_BYTES)
        )));
    }
    let ext = extension(path);
    if let Some(converter) = converter
        && ANYDOC_EXTENSIONS.contains(&ext.as_str())
    {
        let text = converter.convert(data, path, ext.trim_start_matches('.'))?;
        let text = finalize_text(&text)?;
        let notices = if converter.offline() {
            Vec::new()
        } else {
            vec![format!(
                "Injected converter '{}' reports online capability; this extraction seam itself performs no network access, and converter behavior is caller-supplied.",
                converter.name()
            )]
        };
        return Ok(ExtractedDocument {
            text,
            metadata: ConversionMetadata {
                format: ext.trim_start_matches('.').to_owned(),
                converter: converter.name().to_owned(),
                offline: converter.offline(),
                pages: None,
                empty_pages: None,
                truncated: None,
                tables: None,
                images: None,
                notices,
            },
        });
    }
    let format = ext.trim_start_matches('.').to_owned();
    let (text, metadata) = match ext.as_str() {
        ".ipynb" => (
            extract_notebook(data, path)?,
            ConversionMetadata::builtin(&format, "builtin-notebook"),
        ),
        ".docx" | ".docm" => (
            extract_docx(data)?,
            ConversionMetadata::builtin(&format, "builtin-ooxml"),
        ),
        ".xlsx" | ".xlsm" => (
            extract_xlsx(data)?,
            ConversionMetadata::builtin(&format, "builtin-ooxml"),
        ),
        ".pptx" | ".pptm" | ".ppsx" | ".ppsm" => {
            let extracted = pptx::extract(data)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-ooxml");
            metadata.truncated = extracted.truncated.then_some(true);
            if extracted.truncated {
                metadata.notices.push(format!(
                    "PPTX extraction was truncated after {} slide(s) by the bounded slide limit.",
                    extracted.slides
                ));
            }
            (extracted.text, metadata)
        }
        ".odt" | ".ods" | ".odp" => {
            let extracted = odf::extract(data, &ext)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-odf");
            metadata.tables = (extracted.tables > 0).then_some(extracted.tables);
            metadata.truncated = extracted.truncated.then_some(true);
            if extracted.truncated {
                metadata.notices.push(
                    "OpenDocument extraction was truncated by the bounded output limit.".to_owned(),
                );
            }
            (extracted.text, metadata)
        }
        ".rtf" => {
            let extracted = rtf::extract(data)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-rtf");
            metadata.truncated = extracted.truncated.then_some(true);
            if extracted.truncated {
                metadata
                    .notices
                    .push("RTF extraction was truncated by the bounded output limit.".to_owned());
            }
            (extracted.text, metadata)
        }
        ".epub" => {
            let extracted = epub::extract(data)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-epub");
            metadata.truncated = extracted.truncated.then_some(true);
            if extracted.truncated {
                metadata.notices.push(format!(
                    "EPUB extraction was truncated after {} chapter(s) by the bounded output limit.",
                    extracted.chapters
                ));
            }
            (extracted.text, metadata)
        }
        ".pdf" => {
            let mut extracted = pdf::extract(data, path)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-pdf");
            metadata.pages = Some(extracted.pages);
            metadata.empty_pages = Some(extracted.empty_pages);
            metadata.truncated = extracted.truncated.then_some(true);
            metadata.tables = (extracted.tables > 0).then_some(extracted.tables);
            metadata.images = (extracted.images > 0).then_some(extracted.images);
            if extracted.images > 0 {
                metadata.notices.push(format!(
                    "{} PDF image object(s) were emitted as text placeholders; OCR is not attempted offline.",
                    extracted.images
                ));
            }
            if extracted.tables > 0 {
                metadata.notices.push(format!(
                    "{} aligned table(s) were reconstructed from PDF text layout.",
                    extracted.tables
                ));
            }
            if extracted.table_continuations > 0 {
                metadata.notices.push(format!(
                    "{} table continuation(s) across PDF page breaks were merged.",
                    extracted.table_continuations
                ));
            }
            if extracted.form_cycle_skips > 0 {
                metadata.notices.push(format!(
                    "{} recursive PDF form XObject cycle(s) were skipped.",
                    extracted.form_cycle_skips
                ));
            }
            if extracted.form_depth_limit_hits > 0 {
                metadata.notices.push(format!(
                    "{} PDF form XObject invocation(s) exceeded the nesting depth cap.",
                    extracted.form_depth_limit_hits
                ));
            }
            if extracted.form_invocation_limit_hits > 0 {
                metadata.notices.push(format!(
                    "{} PDF form XObject invocation(s) were skipped at the invocation cap.",
                    extracted.form_invocation_limit_hits
                ));
            }
            if extracted.form_decode_failures > 0 {
                metadata.notices.push(format!(
                    "{} PDF form XObject stream(s) could not be decoded.",
                    extracted.form_decode_failures
                ));
            }
            if extracted.truncated {
                metadata.notices.push(
                    "PDF extraction was truncated by the bounded page/character limits.".to_owned(),
                );
            }
            if extracted.empty_pages > 0 {
                metadata.notices.push(format!(
                    "{} of {} PDF page(s) yielded fewer than 20 text characters and may be scanned images or blank.",
                    extracted.empty_pages, extracted.pages
                ));
            }
            if let Some(ocr) = ocr
                && !extracted.empty_page_numbers.is_empty()
            {
                let pages = extracted.empty_page_numbers.clone();
                let request = OcrRequest {
                    format: "pdf",
                    path,
                    pages: &pages,
                };
                match ocr.recognize(&request) {
                    Ok(ocr_text) if !ocr_text.trim().is_empty() => {
                        let all_blank = extracted.text.contains("NEEDS OCR")
                            && extracted.empty_pages >= extracted.pages;
                        if all_blank {
                            extracted.text = format!("{}\n", ocr_text.trim_end());
                        } else {
                            let labels = pages
                                .iter()
                                .map(usize::to_string)
                                .collect::<Vec<_>>()
                                .join(", ");
                            extracted.text.push_str(&format!(
                                "\n\n# ── OCR: page(s) {labels} ──\n{}\n",
                                ocr_text.trim_end()
                            ));
                        }
                        metadata.notices.push(format!(
                            "OCR provider '{}' transcribed {} scanned PDF page(s).",
                            ocr.name(),
                            pages.len()
                        ));
                    }
                    Ok(_) => {
                        metadata.notices.push(format!(
                            "OCR provider '{}' returned no text for {} scanned PDF page(s).",
                            ocr.name(),
                            pages.len()
                        ));
                    }
                    Err(error) => {
                        metadata.notices.push(format!(
                            "OCR provider '{}' failed for {} scanned PDF page(s): {error}",
                            ocr.name(),
                            pages.len()
                        ));
                    }
                }
                if !ocr.offline() {
                    metadata.notices.push(format!(
                        "Injected OCR provider '{}' reports online capability; this extraction seam itself performs no network access, and provider behavior is caller-supplied.",
                        ocr.name()
                    ));
                }
            }
            (extracted.text, metadata)
        }
        ".doc" | ".xls" | ".ppt" | ".pps" | ".pot" => {
            let extracted = legacy_office::extract(data, &ext)?;
            let mut metadata = ConversionMetadata::builtin(&format, "builtin-legacy-office");
            metadata.tables = extracted.sheets;
            metadata.truncated = extracted.truncated.then_some(true);
            if extracted.truncated {
                metadata.notices.push(
                    "Legacy Office extraction was truncated by the bounded output limit."
                        .to_owned(),
                );
            }
            (extracted.text, metadata)
        }
        ".db" | ".sqlite" | ".sqlite3" => (
            extract_sqlite(data)?,
            ConversionMetadata::builtin(&format, "builtin-sqlite"),
        ),
        _ if CONVERTER_ONLY_EXTENSIONS.contains(&ext.as_str()) => {
            return Err(converter_unavailable_error(path, &ext));
        }
        _ => {
            return Err(extraction_error(format!(
                "Unsupported document type: {path:?}"
            )));
        }
    };
    Ok(ExtractedDocument {
        text: finalize_text(&text)?,
        metadata,
    })
}

fn finalize_text(text: &str) -> Result<String, ExtractionError> {
    if text.trim().is_empty() {
        return Err(extraction_error("Document contains no extractable text"));
    }
    let mut trimmed = text.trim_end_matches(['\n', '\r']).to_owned();
    trimmed.push('\n');
    Ok(trimmed)
}

fn converter_unavailable_error(path: &str, ext: &str) -> ExtractionError {
    extraction_error(format!(
        "Cannot convert {path:?}: {ext} needs the optional anydoc converter, which is not available in this offline build (no automatic network conversion or install is attempted). Convert the file yourself via terminal (for example `libreoffice --headless --convert-to txt`) or supply a converter explicitly."
    ))
}

// ---------------------------------------------------------------------------
// Notebooks (.ipynb)
// ---------------------------------------------------------------------------

fn source_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .concat(),
        _ => String::new(),
    }
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|",
        r"\x1b\[[0-?]*[ -/]*[@-~]|",
        r"\x1b[@-Z\\-_]"
    ))
    .expect("ANSI regex")
});

fn strip_ansi(text: &str) -> String {
    ANSI.replace_all(text, "").into_owned()
}

fn clean_stream_text(text: &str) -> String {
    let stripped = strip_ansi(text).replace("\r\n", "\n");
    stripped
        .split('\n')
        .map(|line| {
            line.rsplit('\r')
                .find(|frame| !frame.is_empty())
                .unwrap_or("")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn human_size(bytes: usize) -> String {
    if bytes >= 1024 {
        format!("{} KB", (bytes as f64 / 1024.0).round() as usize)
    } else {
        format!("{bytes} B")
    }
}

fn base64_bytes(payload: &str) -> usize {
    let clean: String = payload
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '/' | '=')
        })
        .collect();
    if clean.is_empty() {
        return 0;
    }
    let padding = clean
        .chars()
        .rev()
        .take_while(|character| *character == '=')
        .count()
        .min(2);
    (clean.len() * 3 / 4).saturating_sub(padding)
}

pub(crate) fn comma_number(value: usize) -> String {
    let digits = value.to_string();
    let mut rendered = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            rendered.push(',');
        }
        rendered.push(character);
    }
    rendered
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_@%+=:,./-".contains(character))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn notebook_output_text(output: &Value) -> String {
    let Some(object) = output.as_object() else {
        return String::new();
    };
    let output_type = object.get("output_type").and_then(Value::as_str);
    match output_type {
        Some("stream") => {
            let body = clean_stream_text(&source_text(object.get("text")));
            if body.trim().is_empty() {
                String::new()
            } else {
                body
            }
        }
        Some("error" | "pyerr") => {
            let traceback = object
                .get("traceback")
                .and_then(Value::as_array)
                .map(|lines| {
                    clean_stream_text(
                        &lines
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                });
            let name = object.get("ename").and_then(Value::as_str).unwrap_or("");
            let value = object.get("evalue").and_then(Value::as_str).unwrap_or("");
            let header = format!("Error: {name}: {value}")
                .trim_end_matches([':', ' '])
                .to_owned();
            let combined = if let Some(traceback) = traceback {
                if traceback.is_empty() {
                    header
                } else {
                    format!("{header}\n{traceback}")
                }
            } else {
                header
            };
            combined.trim_end().to_owned()
        }
        Some("execute_result" | "display_data" | "pyout") => {
            let mut data = object
                .get("data")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if data.is_empty() {
                if let Some(text) = object
                    .get("text")
                    .filter(|value| value.is_string() || value.is_array())
                {
                    data.insert("text/plain".to_owned(), text.clone());
                }
                for (key, mime) in [
                    ("png", "image/png"),
                    ("jpeg", "image/jpeg"),
                    ("svg", "image/svg+xml"),
                    ("html", "text/html"),
                ] {
                    if let Some(value) = object.get(key) {
                        data.insert(mime.to_owned(), value.clone());
                    }
                }
            }
            if data.contains_key("application/vnd.jupyter.widget-view+json") {
                return "[interactive widget — omitted]".to_owned();
            }
            for mime in ["text/plain", "text/markdown"] {
                if let Some(value) = data.get(mime) {
                    let body = clean_stream_text(&source_text(Some(value)));
                    if !body.trim().is_empty() {
                        return body;
                    }
                }
            }
            for (mime, value) in &data {
                if mime.starts_with("image/") {
                    return format!(
                        "[{mime} output — {}, omitted]",
                        human_size(base64_bytes(&source_text(Some(value))))
                    );
                }
            }
            if let Some(value) = data.get("text/html") {
                return format!(
                    "[text/html output — {} chars, omitted]",
                    comma_number(source_text(Some(value)).chars().count())
                );
            }
            let names: Vec<&str> = data.keys().map(String::as_str).collect();
            let label = if names.is_empty() {
                "unknown".to_owned()
            } else {
                names.join(", ")
            };
            format!("[{label} output — omitted]")
        }
        _ => String::new(),
    }
}

fn notebook_outputs(cell: &Value, jq_pointer: &str, filename: &str) -> String {
    let Some(outputs) = cell.get("outputs").and_then(Value::as_array) else {
        return String::new();
    };
    let joined = outputs
        .iter()
        .map(notebook_output_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let length = joined.chars().count();
    if length <= MAX_NOTEBOOK_OUTPUT_CHARS {
        return joined;
    }
    let hint = if !jq_pointer.is_empty() && !filename.is_empty() {
        format!(
            " — full output: jq -r '{jq_pointer}' {}",
            shell_quote(filename)
        )
    } else {
        String::new()
    };
    let omitted = length - MAX_NOTEBOOK_OUTPUT_CHARS;
    let kept: String = joined.chars().take(MAX_NOTEBOOK_OUTPUT_CHARS).collect();
    format!(
        "{kept}\n… [{} output chars truncated{hint}]",
        comma_number(omitted)
    )
}

fn joined(lines: &[String], empty_error: &str) -> Result<String, ExtractionError> {
    if !lines.iter().any(|line| !line.trim().is_empty()) {
        return Err(extraction_error(empty_error));
    }
    let mut text = lines.join("\n");
    while text.ends_with('\n') {
        text.pop();
    }
    text.push('\n');
    Ok(text)
}

fn extract_notebook(data: &[u8], display_path: &str) -> Result<String, ExtractionError> {
    let text = std::str::from_utf8(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data))
        .map_err(|error| extraction_error(format!("Not a valid notebook: {error}")))?;
    let notebook: Value = serde_json::from_str(text)
        .map_err(|error| extraction_error(format!("Not a valid notebook: {error}")))?;
    let Some(object) = notebook.as_object() else {
        return Err(extraction_error("Notebook root is not an object"));
    };
    let mut cells: Vec<(String, &Value)> = Vec::new();
    if let Some(raw_cells) = object.get("cells").and_then(Value::as_array) {
        for (index, cell) in raw_cells.iter().enumerate() {
            cells.push((format!(".cells[{index}].outputs"), cell));
        }
    } else if let Some(worksheets) = object.get("worksheets").and_then(Value::as_array) {
        for (worksheet_index, worksheet) in worksheets.iter().enumerate() {
            let Some(worksheet) = worksheet.as_object() else {
                continue;
            };
            let Some(raw_cells) = worksheet.get("cells").and_then(Value::as_array) else {
                continue;
            };
            for (cell_index, cell) in raw_cells.iter().enumerate() {
                cells.push((
                    format!(".worksheets[{worksheet_index}].cells[{cell_index}].outputs"),
                    cell,
                ));
            }
        }
    }
    if cells.is_empty() {
        return Err(extraction_error("Notebook contains no cells"));
    }
    let mut counts = [("markdown", 0usize), ("code", 0usize), ("raw", 0usize)];
    let mut out: Vec<String> = Vec::new();
    for (jq_pointer, cell) in cells {
        let Some(cell_type) = cell.get("cell_type").and_then(Value::as_str) else {
            continue;
        };
        let (label, slot) = match cell_type {
            "markdown" => ("Markdown", 0),
            "code" => ("Code", 1),
            "raw" => ("Raw", 2),
            _ => continue,
        };
        counts[slot].1 += 1;
        let count = counts[slot].1;
        let suffix = if cell_type == "raw" {
            String::new()
        } else {
            format!(" {count}")
        };
        let source = source_text(cell.get("source"))
            .trim_end_matches('\n')
            .to_owned();
        out.push(format!("# ── {label} cell{suffix} ──"));
        out.push(source);
        out.push(String::new());
        if cell_type == "code" {
            let rendered = notebook_outputs(cell, &jq_pointer, display_path);
            if !rendered.is_empty() {
                out.push(format!("# ── Output (cell {count}) ──"));
                out.push(rendered.trim_end_matches('\n').to_owned());
                out.push(String::new());
            }
        }
    }
    joined(&out, "Notebook contains no readable cells")
}

// ---------------------------------------------------------------------------
// Minimal ZIP + XML readers for OOXML packages
// ---------------------------------------------------------------------------

struct ZipArchive<'a> {
    data: &'a [u8],
    entries: BTreeMap<String, (u16, usize, usize, usize)>, // method, compressed offset, csize, usize
    budget: Cell<usize>,
}

fn safe_zip_entry_name(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') || name.starts_with('/') {
        return false;
    }
    if name.len() >= 3 && name.as_bytes()[1] == b':' && name.as_bytes()[0].is_ascii_alphabetic() {
        return false;
    }
    !name
        .split('/')
        .any(|segment| segment == ".." || segment.contains('\\'))
}

impl<'a> ZipArchive<'a> {
    fn open(data: &'a [u8], kind: &str) -> Result<Self, ExtractionError> {
        Self::open_with_budget(data, kind, MAX_PACKAGE_DECOMPRESSED_BYTES)
    }

    fn open_with_budget(
        data: &'a [u8],
        kind: &str,
        budget: usize,
    ) -> Result<Self, ExtractionError> {
        let eocd = find_eocd(data).ok_or_else(|| {
            extraction_error(format!(
                "Not a valid {kind}: missing end of central directory"
            ))
        })?;
        let total = read_u16(data, eocd + 10).ok_or_else(|| invalid_zip(kind))? as usize;
        if total > MAX_ZIP_ENTRIES {
            return Err(extraction_error(format!(
                "Not a valid {kind}: archive has {total} entries, exceeding the {MAX_ZIP_ENTRIES} entry limit"
            )));
        }
        let offset = read_u32(data, eocd + 16).ok_or_else(|| invalid_zip(kind))? as usize;
        if offset > data.len() {
            return Err(invalid_zip(kind));
        }
        let mut cursor = offset;
        let mut entries = BTreeMap::new();
        for _ in 0..total {
            if read_u32(data, cursor) != Some(0x0201_4b50) {
                return Err(invalid_zip(kind));
            }
            let flags = read_u16(data, cursor + 8).ok_or_else(|| invalid_zip(kind))?;
            if flags & 0x0001 != 0 {
                return Err(extraction_error(format!(
                    "Not a valid {kind}: encrypted archive entries are not supported"
                )));
            }
            let method = read_u16(data, cursor + 10).ok_or_else(|| invalid_zip(kind))?;
            let compressed_size =
                read_u32(data, cursor + 20).ok_or_else(|| invalid_zip(kind))? as usize;
            let uncompressed_size =
                read_u32(data, cursor + 24).ok_or_else(|| invalid_zip(kind))? as usize;
            let name_len = read_u16(data, cursor + 28).ok_or_else(|| invalid_zip(kind))? as usize;
            let extra_len = read_u16(data, cursor + 30).ok_or_else(|| invalid_zip(kind))? as usize;
            let comment_len =
                read_u16(data, cursor + 32).ok_or_else(|| invalid_zip(kind))? as usize;
            let local_offset =
                read_u32(data, cursor + 42).ok_or_else(|| invalid_zip(kind))? as usize;
            let name_start = cursor.checked_add(46).ok_or_else(|| invalid_zip(kind))?;
            let name_end = name_start
                .checked_add(name_len)
                .ok_or_else(|| invalid_zip(kind))?;
            let name_bytes = data
                .get(name_start..name_end)
                .ok_or_else(|| invalid_zip(kind))?;
            let name = String::from_utf8_lossy(name_bytes).into_owned();
            if !safe_zip_entry_name(&name) {
                return Err(extraction_error(format!(
                    "Not a valid {kind}: unsafe archive entry name {name:?}"
                )));
            }
            if read_u32(data, local_offset) != Some(0x0403_4b50) {
                return Err(invalid_zip(kind));
            }
            let local_flags = read_u16(data, local_offset + 6).ok_or_else(|| invalid_zip(kind))?;
            if local_flags & 0x0001 != 0 {
                return Err(extraction_error(format!(
                    "Not a valid {kind}: encrypted archive entries are not supported"
                )));
            }
            let local_method = read_u16(data, local_offset + 8).ok_or_else(|| invalid_zip(kind))?;
            if local_method != method {
                return Err(invalid_zip(kind));
            }
            let local_name_len =
                read_u16(data, local_offset + 26).ok_or_else(|| invalid_zip(kind))? as usize;
            let local_extra_len =
                read_u16(data, local_offset + 28).ok_or_else(|| invalid_zip(kind))? as usize;
            let local_name_start = local_offset
                .checked_add(30)
                .ok_or_else(|| invalid_zip(kind))?;
            let local_name_end = local_name_start
                .checked_add(local_name_len)
                .ok_or_else(|| invalid_zip(kind))?;
            if data.get(local_name_start..local_name_end) != Some(name_bytes) {
                return Err(invalid_zip(kind));
            }
            let payload = local_name_end
                .checked_add(local_extra_len)
                .ok_or_else(|| invalid_zip(kind))?;
            if entries
                .insert(name, (method, payload, compressed_size, uncompressed_size))
                .is_some()
            {
                return Err(extraction_error(format!(
                    "Not a valid {kind}: duplicate archive entry"
                )));
            }
            cursor = name_end
                .checked_add(extra_len)
                .and_then(|value| value.checked_add(comment_len))
                .ok_or_else(|| invalid_zip(kind))?;
        }
        Ok(Self {
            data,
            entries,
            budget: Cell::new(budget),
        })
    }

    fn consume_budget(&self, kind: &str, amount: usize) -> Result<(), ExtractionError> {
        let remaining = self.budget.get();
        if amount > remaining {
            return Err(extraction_error(format!(
                "Not a valid {kind}: archive extraction exceeds the bounded total package size"
            )));
        }
        self.budget.set(remaining - amount);
        Ok(())
    }

    fn read(&self, name: &str, kind: &str) -> Result<Vec<u8>, ExtractionError> {
        let Some(&(method, payload, compressed_size, uncompressed_size)) = self.entries.get(name)
        else {
            return Err(extraction_error(format!("Missing {name}")));
        };
        let end = payload
            .checked_add(compressed_size)
            .ok_or_else(|| invalid_zip(kind))?;
        let raw = self
            .data
            .get(payload..end)
            .ok_or_else(|| invalid_zip(kind))?;
        if uncompress_size_bounded(uncompressed_size).is_none() {
            return Err(extraction_error(format!(
                "Not a valid {kind}: entry exceeds the bounded package part size"
            )));
        }
        if compressed_size == 0 && uncompressed_size == 0 {
            return Ok(Vec::new());
        }
        match method {
            0 => {
                if raw.len() > MAX_DOCUMENT_BYTES {
                    return Err(extraction_error(format!(
                        "Not a valid {kind}: entry exceeds the bounded package part size"
                    )));
                }
                self.consume_budget(kind, raw.len())?;
                Ok(raw.to_vec())
            }
            8 => {
                let mut decoded = Vec::with_capacity(uncompressed_size.min(MAX_DOCUMENT_BYTES));
                let mut limited = DeflateDecoder::new(raw).take(MAX_DOCUMENT_BYTES as u64 + 1);
                limited
                    .read_to_end(&mut decoded)
                    .map_err(|_| invalid_zip(kind))?;
                if decoded.len() > MAX_DOCUMENT_BYTES {
                    return Err(extraction_error(format!(
                        "Not a valid {kind}: entry exceeds the bounded package part size"
                    )));
                }
                self.consume_budget(kind, decoded.len())?;
                Ok(decoded)
            }
            _ => Err(extraction_error(format!(
                "Not a valid {kind}: unsupported compression method"
            ))),
        }
    }
}

fn uncompress_size_bounded(size: usize) -> Option<usize> {
    (size <= MAX_DOCUMENT_BYTES).then_some(size)
}

fn invalid_zip(kind: &str) -> ExtractionError {
    extraction_error(format!("Not a valid {kind}: not a zip file"))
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

#[derive(Debug)]
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

#[derive(Debug)]
enum Node {
    Element(Element),
    Text(String),
}

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

impl Element {
    fn local(&self) -> &str {
        local_name(&self.name)
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name || local_name(key) == name)
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        let mut text = String::new();
        for child in &self.children {
            match child {
                Node::Text(value) => text.push_str(value),
                Node::Element(element) => text.push_str(&element.text()),
            }
        }
        text
    }
}

struct XmlParser<'a> {
    source: &'a str,
    position: usize,
}

impl<'a> XmlParser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source: source.strip_prefix('\u{feff}').unwrap_or(source),
            position: 0,
        }
    }

    fn parse(mut self) -> Result<Element, ExtractionError> {
        let mut stack: Vec<Element> = Vec::new();
        let mut root = None;
        let mut elements_seen = 0usize;
        while let Some(markup) = self.source[self.position..].find('<') {
            let start = self.position + markup;
            if start > self.position {
                let text = &self.source[self.position..start];
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(decode_entities(text)));
                }
            }
            if self.source[start..].starts_with("<!--") {
                let Some(end) = self.source[start + 4..].find("-->") else {
                    return Err(xml_error("unterminated comment"));
                };
                self.position = start + 4 + end + 3;
                continue;
            }
            if self.source[start..].starts_with("<![CDATA[") {
                let Some(end) = self.source[start + 9..].find("]]>") else {
                    return Err(xml_error("unterminated CDATA"));
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(
                        self.source[start + 9..start + 9 + end].to_owned(),
                    ));
                }
                self.position = start + 9 + end + 3;
                continue;
            }
            if self.source[start..].starts_with("<?") {
                let Some(end) = self.source[start + 2..].find("?>") else {
                    return Err(xml_error("unterminated processing instruction"));
                };
                self.position = start + 2 + end + 2;
                continue;
            }
            if self.source[start..].starts_with("<!") {
                let Some(end) = self.source[start..].find('>') else {
                    return Err(xml_error("unterminated declaration"));
                };
                self.position = start + end + 1;
                continue;
            }
            let Some(relative_end) = self.tag_end(start) else {
                return Err(xml_error("unterminated tag"));
            };
            let end = start + relative_end;
            let tag = &self.source[start + 1..end];
            self.position = end + 1;
            if let Some(closing) = tag.strip_prefix('/') {
                let closing = closing.trim();
                let Some(element) = stack.pop() else {
                    return Err(xml_error("unexpected closing tag"));
                };
                if local_name(closing) != element.local() {
                    return Err(xml_error("mismatched closing tag"));
                }
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Element(element));
                } else {
                    root = Some(element);
                    break;
                }
            } else {
                let self_closing = tag.trim_end().ends_with('/');
                let body = if self_closing {
                    tag.trim_end().trim_end_matches('/')
                } else {
                    tag
                };
                elements_seen = elements_seen.saturating_add(1);
                if elements_seen > MAX_XML_ELEMENTS {
                    return Err(xml_error("too many elements"));
                }
                let element = parse_start_tag(body)?;
                if self_closing {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(Node::Element(element));
                    } else {
                        root = Some(element);
                        break;
                    }
                } else {
                    if stack.len() >= MAX_XML_DEPTH {
                        return Err(xml_error("nesting too deep"));
                    }
                    stack.push(element);
                }
            }
        }
        root.ok_or_else(|| xml_error("no root element"))
    }

    fn tag_end(&self, start: usize) -> Option<usize> {
        let bytes = self.source.as_bytes();
        let mut quote = None;
        let mut index = start + 1;
        while index < bytes.len() {
            let byte = bytes[index];
            match quote {
                Some(current) if byte == current => quote = None,
                Some(_) => {}
                None if byte == b'"' || byte == b'\'' => quote = Some(byte),
                None if byte == b'>' => return Some(index - start),
                None => {}
            }
            index += 1;
        }
        None
    }
}

fn parse_start_tag(body: &str) -> Result<Element, ExtractionError> {
    let body = body.trim();
    let name_end = body
        .find(|character: char| character.is_whitespace())
        .unwrap_or(body.len());
    let name = body[..name_end].to_owned();
    if name.is_empty() {
        return Err(xml_error("empty tag name"));
    }
    let mut attrs = Vec::new();
    let mut rest = body[name_end..].trim();
    while !rest.is_empty() {
        let Some(eq) = rest.find('=') else {
            return Err(xml_error("malformed attribute"));
        };
        let key = rest[..eq].trim().to_owned();
        if key.is_empty() {
            return Err(xml_error("empty attribute name"));
        }
        let after = rest[eq + 1..].trim_start();
        let Some(quote) = after.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            return Err(xml_error("unquoted attribute"));
        };
        let Some(end) = after[1..].find(quote) else {
            return Err(xml_error("unterminated attribute"));
        };
        let value = decode_entities(&after[1..1 + end]);
        attrs.push((key, value));
        rest = after[end + 2..].trim_start();
    }
    Ok(Element {
        name,
        attrs,
        children: Vec::new(),
    })
}

fn xml_error(message: &str) -> ExtractionError {
    extraction_error(format!("Malformed XML: {message}"))
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some(end) = tail.find(';') {
            let entity = &tail[1..end];
            let decoded = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{00a0}'),
                "mdash" => Some('\u{2014}'),
                "ndash" => Some('\u{2013}'),
                "hellip" => Some('\u{2026}'),
                "lsquo" => Some('\u{2018}'),
                "rsquo" => Some('\u{2019}'),
                "ldquo" => Some('\u{201c}'),
                "rdquo" => Some('\u{201d}'),
                "bull" => Some('\u{2022}'),
                "copy" => Some('\u{00a9}'),
                "reg" => Some('\u{00ae}'),
                "trade" => Some('\u{2122}'),
                "euro" => Some('\u{20ac}'),
                "pound" => Some('\u{00a3}'),
                "yen" => Some('\u{00a5}'),
                "cent" => Some('\u{00a2}'),
                "sect" => Some('\u{00a7}'),
                "para" => Some('\u{00b6}'),
                "deg" => Some('\u{00b0}'),
                "plusmn" => Some('\u{00b1}'),
                "times" => Some('\u{00d7}'),
                "divide" => Some('\u{00f7}'),
                "frac12" => Some('\u{00bd}'),
                "eacute" => Some('\u{00e9}'),
                "egrave" => Some('\u{00e8}'),
                "agrave" => Some('\u{00e0}'),
                "ccedil" => Some('\u{00e7}'),
                "uuml" => Some('\u{00fc}'),
                "ouml" => Some('\u{00f6}'),
                "auml" => Some('\u{00e4}'),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(character) = decoded {
                out.push(character);
                rest = &tail[end + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn parse_xml(data: &[u8], name: &str) -> Result<Element, ExtractionError> {
    let text = std::str::from_utf8(data)
        .map_err(|_| extraction_error(format!("Malformed XML in {name}: invalid UTF-8")))?;
    XmlParser::new(text).parse().map_err(|error| {
        extraction_error(format!(
            "Malformed XML in {name}: {}",
            error.0.trim_start_matches("Malformed XML: ")
        ))
    })
}

// ---------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------

fn collect_paragraphs(element: &Element, out: &mut Vec<String>) {
    if element.local() == "rt" {
        return;
    }
    if element.local() == "p" {
        let mut text = String::new();
        paragraph_text(element, &mut text);
        out.extend(text.split('\n').map(str::to_owned));
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_paragraphs(child, out);
        }
    }
}

fn paragraph_text(element: &Element, out: &mut String) {
    if element.local() == "rt" {
        return;
    }
    for child in &element.children {
        match child {
            Node::Text(text) => out.push_str(text),
            Node::Element(child) => match child.local() {
                "t" => out.push_str(&child.text()),
                "tab" => out.push('\t'),
                "br" | "cr" => out.push('\n'),
                _ => paragraph_text(child, out),
            },
        }
    }
}

fn extract_docx(data: &[u8]) -> Result<String, ExtractionError> {
    let archive = ZipArchive::open(data, "DOCX")?;
    let document = archive.read("word/document.xml", "DOCX")?;
    let root = parse_xml(&document, "word/document.xml")?;
    let mut lines = Vec::new();
    collect_paragraphs(&root, &mut lines);
    joined(&lines, "DOCX contains no extractable text")
}

// ---------------------------------------------------------------------------
// XLSX
// ---------------------------------------------------------------------------

fn string_item_text(item: &Element) -> String {
    let mut text = String::new();
    for child in &item.children {
        if let Node::Element(child) = child {
            match child.local() {
                "t" => text.push_str(&child.text()),
                "r" => {
                    for grandchild in &child.children {
                        if let Node::Element(grandchild) = grandchild
                            && grandchild.local() == "t"
                        {
                            text.push_str(&grandchild.text());
                        }
                    }
                }
                _ => {}
            }
        }
    }
    text
}

fn col_index(reference: &str) -> usize {
    let mut index = 0usize;
    for character in reference
        .chars()
        .take_while(|character| character.is_ascii_alphabetic())
    {
        index = index * 26 + (character.to_ascii_uppercase() as usize - 'A' as usize + 1);
    }
    index.saturating_sub(1)
}

fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

fn sheet_rows(xml: &[u8], shared: &[String]) -> Result<Vec<Vec<String>>, ExtractionError> {
    let root = parse_xml(xml, "worksheet")?;
    let mut rows = Vec::new();
    collect_rows(&root, shared, &mut rows);
    rows.truncate(MAX_XLSX_ROWS_PER_SHEET);
    while rows
        .last()
        .is_some_and(|row| row.iter().all(|value| value.trim().is_empty()))
    {
        rows.pop();
    }
    Ok(rows)
}

fn collect_rows(element: &Element, shared: &[String], rows: &mut Vec<Vec<String>>) {
    if element.local() == "row" {
        if rows.len() >= MAX_XLSX_ROWS_PER_SHEET {
            return;
        }
        let mut cells = BTreeMap::new();
        let mut max_col: isize = -1;
        for cell in &element.children {
            if let Node::Element(cell) = cell
                && cell.local() == "c"
            {
                let col = cell
                    .attr("r")
                    .filter(|reference| !reference.is_empty())
                    .map(col_index)
                    .map(|value| value as isize)
                    .unwrap_or(max_col + 1);
                if col >= 0 && (col as usize) < MAX_XLSX_COLS {
                    cells.insert(col as usize, cell_value(cell, shared));
                    max_col = max_col.max(col);
                }
            }
        }
        let mut row = Vec::new();
        if max_col >= 0 {
            for col in 0..=(max_col as usize) {
                row.push(cells.get(&col).cloned().unwrap_or_default());
            }
        }
        rows.push(row);
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_rows(child, shared, rows);
        }
    }
}

fn cell_value(cell: &Element, shared: &[String]) -> String {
    let mut value = String::new();
    for child in &cell.children {
        if let Node::Element(child) = child
            && child.local() == "v"
        {
            value = child.text();
            break;
        }
    }
    let kind = cell.attr("t").unwrap_or("");
    match kind {
        "s" => value
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|index| shared.get(index).cloned())
            .unwrap_or_default(),
        "inlineStr" => {
            let inline = cell.children.iter().find_map(|child| match child {
                Node::Element(child) if child.local() == "is" => Some(child),
                _ => None,
            });
            inline.map(string_item_text).unwrap_or_default()
        }
        "b" => {
            if matches!(value.trim(), "1" | "true" | "TRUE") {
                "TRUE".to_owned()
            } else {
                "FALSE".to_owned()
            }
        }
        "e" => {
            if value.is_empty() {
                "#ERROR".to_owned()
            } else {
                value
            }
        }
        _ => value,
    }
}

fn extract_xlsx(data: &[u8]) -> Result<String, ExtractionError> {
    let archive = ZipArchive::open(data, "XLSX")?;
    let shared = match archive.read("xl/sharedStrings.xml", "XLSX") {
        Ok(xml) => match parse_xml(&xml, "xl/sharedStrings.xml") {
            Ok(root) => collect_shared_strings_owned(&root),
            Err(_) => Vec::new(),
        },
        Err(_) => Vec::new(),
    };
    let mut relationships: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(xml) = archive.read("xl/_rels/workbook.xml.rels", "XLSX")
        && let Ok(root) = parse_xml(&xml, "xl/_rels/workbook.xml.rels")
    {
        collect_relationships(&root, &mut relationships);
    }
    let workbook = archive.read("xl/workbook.xml", "XLSX")?;
    let workbook = parse_xml(&workbook, "xl/workbook.xml")?;
    let mut sheets = Vec::new();
    collect_sheets(&workbook, &mut sheets);
    let mut out = Vec::new();
    for sheet in sheets {
        let name = sheet.attr("name").unwrap_or("Sheet");
        let state = sheet.attr("state").unwrap_or("visible");
        if state == "hidden" || state == "veryHidden" {
            continue;
        }
        let id = sheet
            .attr("id")
            .or_else(|| {
                sheet
                    .attrs
                    .iter()
                    .find_map(|(key, value)| (local_name(key) == "id").then_some(value.as_str()))
            })
            .unwrap_or("");
        let target = relationships.get(id).map(String::as_str).unwrap_or("");
        let target = target.trim_start_matches('/');
        let part = if target.starts_with("xl/") {
            normalize_posix(target)
        } else {
            normalize_posix(&format!("xl/{target}"))
        };
        if !archive.entries.contains_key(&part) {
            continue;
        }
        let Ok(xml) = archive.read(&part, "XLSX") else {
            continue;
        };
        if let Ok(rows) = sheet_rows(&xml, &shared) {
            out.push(format!("# ── Sheet: {name} ──"));
            if rows.is_empty() {
                out.push("(empty)".to_owned());
            } else {
                for row in rows {
                    out.push(row.join("\t"));
                }
            }
            out.push(String::new());
        }
    }
    joined(&out, "XLSX has no visible sheets with content")
}

fn collect_shared_strings(element: &Element, out: &mut Vec<String>) {
    if element.local() == "si" {
        out.push(string_item_text(element));
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_shared_strings(child, out);
        }
    }
}

fn collect_shared_strings_owned(root: &Element) -> Vec<String> {
    let mut out = Vec::new();
    collect_shared_strings(root, &mut out);
    out
}

fn collect_relationships(element: &Element, out: &mut BTreeMap<String, String>) {
    if element.local() == "Relationship" {
        if let (Some(id), Some(target)) = (element.attr("Id"), element.attr("Target")) {
            out.insert(id.to_owned(), target.to_owned());
        }
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_relationships(child, out);
        }
    }
}

fn collect_sheets<'a>(element: &'a Element, out: &mut Vec<&'a Element>) {
    if element.local() == "sheet" {
        out.push(element);
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_sheets(child, out);
        }
    }
}

// ---------------------------------------------------------------------------
// SQLite (.db / .sqlite / .sqlite3)
// ---------------------------------------------------------------------------

fn extract_sqlite(data: &[u8]) -> Result<String, ExtractionError> {
    if !data.starts_with(SQLITE_MAGIC) {
        return Err(extraction_error(
            "not a SQLite database (magic bytes do not match)",
        ));
    }
    let mut temporary = tempfile::NamedTempFile::new()
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    temporary
        .write_all(data)
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    temporary
        .flush()
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    let connection = rusqlite::Connection::open_with_flags(
        temporary.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    let mut statement = connection
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type DESC, name")
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    let objects = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
    let tables: Vec<_> = objects
        .iter()
        .filter(|(kind, _, _)| kind == "table")
        .collect();
    let others: Vec<_> = objects
        .iter()
        .filter(|(kind, _, _)| kind != "table")
        .collect();
    let mut out = vec![
        "# SQLite database".to_owned(),
        String::new(),
        format!(
            "{} table(s), {} index/view/trigger(s)",
            tables.len(),
            others.len()
        ),
    ];
    for (_, name, sql) in tables.iter().take(SQLITE_MAX_TABLES) {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {quoted}"), [], |row| {
                row.get(0)
            })
            .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
        out.push(String::new());
        out.push(format!(
            "## {name}  ({} rows)",
            comma_number(count.max(0) as usize)
        ));
        out.push(sql.trim().to_owned());
        let mut preview = connection
            .prepare(&format!(
                "SELECT * FROM {quoted} LIMIT {SQLITE_PREVIEW_ROWS}"
            ))
            .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
        let columns: Vec<String> = preview
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let rows = preview
            .query_map([], |row| {
                let mut cells = Vec::with_capacity(columns.len());
                for index in 0..columns.len() {
                    let value: rusqlite::types::Value = row.get(index)?;
                    cells.push(sqlite_cell(&value));
                }
                Ok(cells)
            })
            .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| extraction_error(format!("SQLite read failed: {error}")))?;
        if !rows.is_empty() {
            out.push(format!("| {} |", columns.join(" | ")));
            out.push(format!("|{}", "---|".repeat(columns.len())));
            for row in rows {
                out.push(format!("| {} |", row.join(" | ")));
            }
        }
    }
    if tables.len() > SQLITE_MAX_TABLES {
        out.push(format!(
            "\n... {} more tables omitted",
            tables.len() - SQLITE_MAX_TABLES
        ));
    }
    if !others.is_empty() {
        out.push(String::new());
        out.push("## Indexes / views / triggers".to_owned());
        for (kind, name, _) in others {
            out.push(format!("- {kind} {name}"));
        }
    }
    out.push(String::new());
    out.push(
        "Query it with the terminal: sqlite3 <path> 'SELECT ...'  (or Python's sqlite3 module)."
            .to_owned(),
    );
    Ok(out.join("\n"))
}

fn sqlite_cell(value: &rusqlite::types::Value) -> String {
    match value {
        rusqlite::types::Value::Null => "NULL".to_owned(),
        rusqlite::types::Value::Integer(number) => number.to_string(),
        rusqlite::types::Value::Real(number) => number.to_string(),
        rusqlite::types::Value::Text(text) => {
            let escaped = text.replace('|', "\\|").replace('\n', " ");
            if escaped.chars().count() <= SQLITE_CELL_CHARS {
                escaped
            } else {
                let mut shortened: String = escaped.chars().take(SQLITE_CELL_CHARS - 1).collect();
                shortened.push('…');
                shortened
            }
        }
        rusqlite::types::Value::Blob(blob) => format!("<blob {} bytes>", blob.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zip_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
        // Tiny stored ZIP builder for tests.
        let mut data = Vec::new();
        let mut central = Vec::new();
        for (name, contents) in files {
            let offset = data.len() as u32;
            data.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            data.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            data.extend_from_slice(&crc32(contents).to_le_bytes());
            data.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            data.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            data.extend_from_slice(&(name.len() as u16).to_le_bytes());
            data.extend_from_slice(&0u16.to_le_bytes());
            data.extend_from_slice(name.as_bytes());
            data.extend_from_slice(contents);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            central.extend_from_slice(&crc32(contents).to_le_bytes());
            central.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            central.extend_from_slice(&(contents.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let central_offset = data.len() as u32;
        data.extend_from_slice(&central);
        data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        data.extend_from_slice(&[0, 0, 0, 0]);
        data.extend_from_slice(&(files.len() as u16).to_le_bytes());
        data.extend_from_slice(&(files.len() as u16).to_le_bytes());
        data.extend_from_slice(&(central.len() as u32).to_le_bytes());
        data.extend_from_slice(&central_offset.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn extracts_notebook_cells_and_outputs() {
        let notebook = serde_json::json!({
            "cells": [
                {"cell_type": "markdown", "source": ["# Title\n", "para"]},
                {"cell_type": "code", "source": "print(1)",
                 "outputs": [
                    {"output_type": "stream", "text": ["\u{1b}[31mred\u{1b}[0m\n", "loss=0.42\n"]},
                    {"output_type": "display_data", "data": {"image/png": "A".repeat(4096)}}
                 ]}
            ]
        });
        let text = extract_notebook(notebook.to_string().as_bytes(), "nb.ipynb").unwrap();
        assert!(text.contains("# ── Markdown cell 1 ──\n# Title\npara"));
        assert!(text.contains("# ── Code cell 1 ──\nprint(1)"));
        assert!(text.contains("# ── Output (cell 1) ──\nred\nloss=0.42"));
        assert!(text.contains("[image/png output — 3 KB, omitted]"));
        assert!(!text.contains("\u{1b}"));
        assert!(extract_notebook(b"{}", "empty.ipynb").is_err());
    }

    #[test]
    fn extracts_docx_paragraphs_from_a_zip() {
        let xml = br#"<?xml version="1.0"?><w:document xmlns:w="x"><w:body>
            <w:p><w:r><w:t>Hello </w:t></w:r><w:r><w:t>World</w:t></w:r></w:p>
            <w:p><w:r><w:t>Second</w:t><w:tab/><w:t>part</w:t></w:r></w:p>
            <w:p><w:r><w:t>phone</w:t><w:rt><w:r><w:t>guide</w:t></w:r></w:rt></w:r></w:p>
        </w:body></w:document>"#;
        let zip = zip_stored(&[("word/document.xml", xml)]);
        let text = extract_docx(&zip).unwrap();
        assert_eq!(text, "Hello World\nSecond\tpart\nphone\n");
        assert!(
            extract_docx(b"not a zip")
                .unwrap_err()
                .0
                .contains("Not a valid DOCX")
        );
    }

    #[test]
    fn extracts_visible_xlsx_sheets() {
        let workbook = br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>
            <sheet name="Data" sheetId="1" r:id="rId1"/>
            <sheet name="Hidden" sheetId="2" state="hidden" r:id="rId2"/>
        </sheets></workbook>"#;
        let rels = br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
            <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
            <Relationship Id="rId2" Target="worksheets/sheet2.xml"/>
        </Relationships>"#;
        let shared = br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><si><t>Name</t></si><si><t>Score</t></si><si><t>Alice</t></si></sst>"#;
        let sheet1 = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
            <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
            <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>95</v></c></row>
        </sheetData></worksheet>"#;
        let sheet2 = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
            <row r="1"><c r="A1" t="str"><v>SECRETDATA</v></c></row>
        </sheetData></worksheet>"#;
        let zip = zip_stored(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet1),
            ("xl/worksheets/sheet2.xml", sheet2),
        ]);
        let text = extract_xlsx(&zip).unwrap();
        assert!(text.contains("# ── Sheet: Data ──"), "{text}");
        assert!(text.contains("Name\tScore\nAlice\t95"), "{text}");
        assert!(!text.contains("Hidden"));
        assert!(!text.contains("SECRETDATA"));
        assert!(
            extract_xlsx(b"nope")
                .unwrap_err()
                .0
                .contains("Not a valid XLSX")
        );
    }

    #[test]
    fn archive_guards_reject_encryption_traversal_entry_floods_and_bombs() {
        let zip = zip_stored(&[("word/document.xml", b"<w:document/>")]);
        let central = zip
            .windows(4)
            .position(|window| window == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let mut encrypted = zip.clone();
        encrypted[central + 8] = 1;
        let error = extract_docx(&encrypted).unwrap_err().0;
        assert!(error.contains("encrypted"), "{error}");

        let traversal = zip_stored(&[("../evil.xml", b"<x/>")]);
        let error = extract_docx(&traversal).unwrap_err().0;
        assert!(error.contains("unsafe archive entry name"), "{error}");

        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES)
            .map(|index| format!("word/x{index}.xml"))
            .collect();
        let files: Vec<(&str, &[u8])> =
            names.iter().map(|name| (name.as_str(), &b""[..])).collect();
        let flooded = zip_stored(&files);
        let error = extract_docx(&flooded).unwrap_err().0;
        assert!(error.contains("entry limit"), "{error}");

        let budget_zip = zip_stored(&[("word/document.xml", b"0123456789")]);
        let archive = ZipArchive::open_with_budget(&budget_zip, "DOCX", 4).unwrap();
        let error = archive.read("word/document.xml", "DOCX").unwrap_err().0;
        assert!(error.contains("bounded total package size"), "{error}");

        // A declared uncompressed size past the per-part cap is rejected before inflating.
        let mut header_bomb = zip_stored(&[("word/document.xml", b"ok")]);
        let central = header_bomb
            .windows(4)
            .position(|window| window == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        let oversized = (MAX_DOCUMENT_BYTES as u32 + 1).to_le_bytes();
        header_bomb[central + 24..central + 28].copy_from_slice(&oversized);
        let error = extract_docx(&header_bomb).unwrap_err().0;
        assert!(error.contains("bounded package part size"), "{error}");
    }

    #[test]
    fn xml_parser_rejects_deep_nesting_and_mismatched_tags() {
        let nested = format!(
            "<w:document xmlns:w=\"x\">{}{}</w:document>",
            "<w:p>".repeat(MAX_XML_DEPTH + 2),
            "</w:p>".repeat(MAX_XML_DEPTH + 2)
        );
        let error = parse_xml(nested.as_bytes(), "word/document.xml")
            .unwrap_err()
            .0;
        assert!(error.contains("nesting too deep"), "{error}");
        assert!(parse_xml(b"<a><b></a></b>", "x.xml").is_err());
    }

    struct FakeOcr {
        name: &'static str,
        offline: bool,
        result: Result<String, ExtractionError>,
        seen: std::sync::Mutex<Vec<(String, Vec<usize>)>>,
    }

    impl OcrProvider for FakeOcr {
        fn name(&self) -> &str {
            self.name
        }
        fn offline(&self) -> bool {
            self.offline
        }
        fn recognize(&self, request: &OcrRequest<'_>) -> Result<String, ExtractionError> {
            self.seen
                .lock()
                .unwrap()
                .push((request.path.to_owned(), request.pages.to_vec()));
            self.result.clone()
        }
    }

    fn blank_pdf() -> Vec<u8> {
        b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
          2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
          3 0 obj << /Type /Page /Parent 2 0 R /Contents 4 0 R >> endobj\n\
          4 0 obj << /Length 0 >> stream\n\nendstream endobj\n%%EOF\n"
            .to_vec()
    }

    #[test]
    fn ocr_seam_transcribes_blank_pdf_pages_and_reports_provider_metadata() {
        let provider = FakeOcr {
            name: "fake-ocr",
            offline: true,
            result: Ok("Recovered scanned text".to_owned()),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let document = extract_document_with_options(
            &blank_pdf(),
            "scan.pdf",
            ExtractionOptions {
                converter: None,
                ocr: Some(&provider),
            },
        )
        .unwrap();
        assert!(
            document.text.contains("Recovered scanned text"),
            "{}",
            document.text
        );
        assert!(!document.text.contains("NEEDS OCR"), "{}", document.text);
        assert_eq!(document.metadata.converter, "builtin-pdf");
        assert!(document.metadata.notices.iter().any(|notice| {
            notice.contains("OCR provider 'fake-ocr' transcribed 1 scanned PDF page")
        }));
        assert_eq!(
            *provider.seen.lock().unwrap(),
            vec![("scan.pdf".to_owned(), vec![1])]
        );

        let failing = FakeOcr {
            name: "broken-ocr",
            offline: false,
            result: Err(extraction_error("hosted route unavailable")),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let document = extract_document_with_options(
            &blank_pdf(),
            "scan.pdf",
            ExtractionOptions {
                converter: None,
                ocr: Some(&failing),
            },
        )
        .unwrap();
        assert!(document.text.contains("NEEDS OCR"), "{}", document.text);
        assert!(
            document
                .metadata
                .notices
                .iter()
                .any(|notice| notice.contains("OCR provider 'broken-ocr' failed")),
            "{:?}",
            document.metadata.notices
        );
        assert!(
            document
                .metadata
                .notices
                .iter()
                .any(|notice| notice.contains("online capability")),
            "{:?}",
            document.metadata.notices
        );
    }

    #[test]
    fn pdf_form_diagnostics_surface_as_conversion_notices() {
        let pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
            2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
            3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 5 0 R >> >> /Contents 4 0 R >> endobj\n\
            4 0 obj << /Length 11 >> stream\nq /Fm1 Do Q\nendstream endobj\n\
            5 0 obj << /Type /XObject /Subtype /Form /Resources << /XObject << /Fm1 5 0 R >> >> /Length 33 >> stream\nBT (Loop) Tj ET q /Fm1 Do Q\nendstream endobj\n%%EOF\n";
        let document = extract_document(pdf, "cycle.pdf", None).unwrap();
        assert!(document.text.contains("Loop"), "{}", document.text);
        assert!(
            document
                .metadata
                .notices
                .iter()
                .any(|notice| notice.contains("form XObject cycle")),
            "{:?}",
            document.metadata.notices
        );
    }

    #[test]
    fn pptx_slide_cap_surfaces_truncation_notice() {
        let slide_xml = b"<?xml version=\"1.0\"?><p:sld xmlns:p=\"u\" xmlns:a=\"a\"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Slide body</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>";
        let names: Vec<String> = (1..=1001)
            .map(|index| format!("ppt/slides/slide{index}.xml"))
            .collect();
        let contents: Vec<Vec<u8>> = (0..names.len()).map(|_| slide_xml.to_vec()).collect();
        let files: Vec<(&str, &[u8])> = names
            .iter()
            .zip(contents.iter())
            .map(|(name, contents)| (name.as_str(), contents.as_slice()))
            .collect();
        let package = zip_stored(&files);
        let document = extract_document(&package, "deck.pptx", None).unwrap();
        assert_eq!(document.metadata.truncated, Some(true));
        assert!(document.text.contains("Slide body"));
        assert!(
            document
                .metadata
                .notices
                .iter()
                .any(|notice| notice.contains("truncated after 1000 slide"))
        );
    }

    #[test]
    fn sqlite_extracts_schema_and_preview() {
        let temporary = tempfile::NamedTempFile::new().unwrap();
        {
            let connection = rusqlite::Connection::open(temporary.path()).unwrap();
            connection
                .execute("CREATE TABLE t (name TEXT, score INTEGER)", [])
                .unwrap();
            connection
                .execute("INSERT INTO t VALUES ('alpha', 1), ('beta|two', 2)", [])
                .unwrap();
        }
        let bytes = std::fs::read(temporary.path()).unwrap();
        let text = extract_sqlite(&bytes).unwrap();
        assert!(text.starts_with("# SQLite database\n\n1 table(s), 0 index/view/trigger(s)"));
        assert!(text.contains("## t  (2 rows)"));
        assert!(text.contains("| alpha | 1 |"));
        assert!(text.contains("| beta\\|two | 2 |"));
        assert!(
            extract_sqlite(b"not sqlite")
                .unwrap_err()
                .0
                .contains("magic bytes")
        );
    }
}
