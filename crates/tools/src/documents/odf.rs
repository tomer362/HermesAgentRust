//! Offline OpenDocument (`.odt`, `.ods`, `.odp`) text extraction from the
//! package's `content.xml` using the shared XML/ZIP readers.

use super::{Element, ExtractionError, Node, ZipArchive, extraction_error, parse_xml};

const MAX_ODF_CHARS: usize = 8 * 1024 * 1024;
const MAX_ODF_ROWS: usize = 5_000;
const MAX_ODF_COLUMNS: usize = 256;
const MAX_TABLE_REPEAT: usize = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Spreadsheet,
    Presentation,
}

pub(super) struct OdfExtraction {
    pub text: String,
    pub tables: usize,
    pub truncated: bool,
}

fn skippable(element: &Element) -> bool {
    matches!(
        element.local(),
        "annotation" | "note" | "notes" | "tracked-changes" | "cell-comment" | "soft-page-break"
    )
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character == ' ' {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(' ');
        } else if character.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space && !out.ends_with(' ') {
                out.push(' ');
            }
            pending_space = false;
            out.push(character);
        }
    }
    while out.ends_with(' ') {
        out.pop();
    }
    out
}

fn inline_text(element: &Element, out: &mut String) {
    if skippable(element) {
        return;
    }
    match element.local() {
        "s" => {
            let count = element
                .attr("c")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(1)
                .min(256);
            for _ in 0..count {
                out.push(' ');
            }
            return;
        }
        "tab" => {
            out.push('\t');
            return;
        }
        "line-break" => {
            out.push('\n');
            return;
        }
        _ => {}
    }
    for child in &element.children {
        match child {
            Node::Text(text) => out.push_str(text),
            Node::Element(child) => inline_text(child, out),
        }
    }
}

fn block_text(element: &Element) -> String {
    let mut text = String::new();
    inline_text(element, &mut text);
    if !text.contains('\n') {
        return collapse_whitespace(&text);
    }
    text.split('\n')
        .map(collapse_whitespace)
        .collect::<Vec<_>>()
        .join("\n")
}

struct TableRows {
    rows: Vec<String>,
    chars: usize,
    truncated: bool,
}

impl TableRows {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            chars: 0,
            truncated: false,
        }
    }

    fn push(&mut self, row: String) {
        if self.rows.len() >= MAX_ODF_ROWS || self.chars >= MAX_ODF_CHARS {
            self.truncated = true;
            return;
        }
        let remaining = MAX_ODF_CHARS.saturating_sub(self.chars);
        if row.len() > remaining {
            self.truncated = true;
            self.rows.push(row.chars().take(remaining).collect());
            self.chars = MAX_ODF_CHARS;
            return;
        }
        self.chars += row.len() + 1;
        self.rows.push(row);
    }
}

fn collect_table(element: &Element, kind: Kind, out: &mut Vec<String>, tables: &mut usize) -> bool {
    let name = element
        .attr("name")
        .unwrap_or(if kind == Kind::Spreadsheet {
            "Sheet"
        } else {
            "Table"
        });
    if *tables < 200 {
        out.push(format!(
            "# ── {}: {name} ──",
            if kind == Kind::Spreadsheet {
                "Sheet"
            } else {
                "Table"
            }
        ));
        *tables += 1;
    }
    let mut rows = TableRows::new();
    collect_table_rows(element, &mut rows);
    while rows.rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.rows.pop();
    }
    if rows.rows.is_empty() {
        out.push("(empty)".to_owned());
    } else {
        out.extend(rows.rows);
    }
    out.push(String::new());
    rows.truncated
}

fn collect_table_rows(element: &Element, rows: &mut TableRows) {
    if skippable(element) || rows.truncated {
        return;
    }
    if element.local() == "table-row" {
        let mut cells = Vec::new();
        collect_cells(element, &mut cells);
        while cells.last().is_some_and(|cell| cell.is_empty()) {
            cells.pop();
        }
        let repeat = element
            .attr("number-rows-repeated")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_TABLE_REPEAT);
        let has_content = cells.iter().any(|cell| !cell.trim().is_empty());
        let actual = if has_content {
            repeat.min(MAX_ODF_ROWS.saturating_sub(rows.rows.len()))
        } else {
            1
        };
        let row = cells.join("\t");
        for _ in 0..actual {
            rows.push(row.clone());
            if rows.truncated {
                break;
            }
        }
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_table_rows(child, rows);
        }
    }
}

fn collect_cells(element: &Element, cells: &mut Vec<String>) {
    if skippable(element) {
        return;
    }
    let local = element.local();
    if local == "table-cell" || local == "covered-table-cell" {
        let text = if local == "covered-table-cell" {
            String::new()
        } else {
            let mut parts = Vec::new();
            collect_paragraphs(element, &mut parts);
            if parts.is_empty() {
                let mut inline = String::new();
                inline_text(element, &mut inline);
                collapse_whitespace(&inline)
            } else {
                parts.join(" ")
            }
        };
        let repeat = element
            .attr("number-columns-repeated")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_ODF_COLUMNS);
        let span = element
            .attr("number-columns-spanned")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, MAX_ODF_COLUMNS);
        let total = repeat.saturating_mul(span).min(MAX_ODF_COLUMNS);
        for index in 0..total {
            if cells.len() >= MAX_ODF_COLUMNS {
                break;
            }
            cells.push(if index < repeat {
                text.clone()
            } else {
                String::new()
            });
        }
        return;
    }
    if element.local() == "table" {
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_cells(child, cells);
        }
    }
}

fn collect_paragraphs(element: &Element, out: &mut Vec<String>) {
    if skippable(element) {
        return;
    }
    if matches!(element.local(), "p" | "h") {
        let text = block_text(element);
        if !text.is_empty() {
            out.push(text);
        }
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_paragraphs(child, out);
        }
    }
}

fn walk(
    element: &Element,
    kind: Kind,
    out: &mut Vec<String>,
    slide: &mut usize,
    tables: &mut usize,
    truncated: &mut bool,
) {
    if skippable(element) {
        return;
    }
    match kind {
        Kind::Text => {
            if matches!(element.local(), "p" | "h") {
                let text = block_text(element);
                if !text.is_empty() {
                    out.push(text);
                }
                return;
            }
            if element.local() == "table" {
                *truncated |= collect_table(element, kind, out, tables);
                return;
            }
        }
        Kind::Spreadsheet => {
            if element.local() == "table" {
                *truncated |= collect_table(element, kind, out, tables);
                return;
            }
        }
        Kind::Presentation => {
            if element.local() == "page" {
                *slide += 1;
                let name = element.attr("name").unwrap_or("");
                if name.is_empty() {
                    out.push(format!("# ── Slide {} ──", *slide));
                } else {
                    out.push(format!("# ── Slide {}: {name} ──", *slide));
                }
                let mut paragraphs = Vec::new();
                collect_paragraphs(element, &mut paragraphs);
                out.extend(paragraphs);
                out.push(String::new());
                return;
            }
            if element.local() == "table" {
                *truncated |= collect_table(element, kind, out, tables);
                return;
            }
        }
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            walk(child, kind, out, slide, tables, truncated);
        }
    }
}

pub(super) fn extract(data: &[u8], extension: &str) -> Result<OdfExtraction, ExtractionError> {
    let kind_name = match extension {
        ".odt" => "ODT",
        ".ods" => "ODS",
        ".odp" => "ODP",
        _ => return Err(extraction_error("Unsupported OpenDocument type")),
    };
    let kind = match extension {
        ".odt" => Kind::Text,
        ".ods" => Kind::Spreadsheet,
        _ => Kind::Presentation,
    };
    let archive = ZipArchive::open(data, kind_name)?;
    let content = archive.read("content.xml", kind_name)?;
    let root = parse_xml(&content, "content.xml")?;
    let mut out = Vec::new();
    let mut slide = 0usize;
    let mut tables = 0usize;
    let mut truncated = false;
    walk(
        &root,
        kind,
        &mut out,
        &mut slide,
        &mut tables,
        &mut truncated,
    );
    while out.last().is_some_and(|line| line.is_empty()) {
        out.pop();
    }
    if out.iter().all(|line| line.trim().is_empty()) {
        return Err(extraction_error(format!(
            "{kind_name} contains no extractable text"
        )));
    }
    let mut text = out.join("\n");
    let mut chars = 0usize;
    let limited: String = text
        .chars()
        .take_while(|character| {
            if chars >= MAX_ODF_CHARS {
                return false;
            }
            chars += 1;
            let _ = character;
            true
        })
        .collect();
    if limited.chars().count() < text.chars().count() {
        truncated = true;
        text = limited;
        text.push_str("\n… [ODF extraction truncated at the bounded output limit]");
    }
    text.push('\n');
    Ok(OdfExtraction {
        text,
        tables,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_compiles_with_shared_parent_types() {
        let _ = std::mem::size_of::<Node>();
    }
}
