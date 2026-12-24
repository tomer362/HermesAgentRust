//! Offline OpenDocument (`.odt`, `.ods`, `.odp`) text extraction from the
//! package's `content.xml` using the shared XML/ZIP readers.

use super::{Element, ExtractionError, Node, ZipArchive, extraction_error, parse_xml};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Spreadsheet,
    Presentation,
}

fn skippable(element: &Element) -> bool {
    matches!(
        element.local(),
        "annotation" | "notes" | "tracked-changes" | "cell-comment"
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
            out.push(' ');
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
    collapse_whitespace(&text)
}

fn collect_table(element: &Element, out: &mut Vec<String>) {
    let name = element.attr("name").unwrap_or("Table");
    out.push(format!("# ── Sheet: {name} ──"));
    let mut rows = Vec::new();
    collect_table_rows(element, &mut rows);
    if rows.is_empty() {
        out.push("(empty)".to_owned());
    } else {
        out.extend(rows);
    }
    out.push(String::new());
}

fn collect_table_rows(element: &Element, rows: &mut Vec<String>) {
    if skippable(element) {
        return;
    }
    if element.local() == "table-row" {
        let mut cells = Vec::new();
        collect_cells(element, &mut cells);
        while cells.last().is_some_and(|cell: &String| cell.is_empty()) {
            cells.pop();
        }
        rows.push(cells.join("\t"));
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
    if element.local() == "table-cell" {
        let mut parts = Vec::new();
        collect_paragraphs(element, &mut parts);
        let text = if parts.is_empty() {
            let mut inline = String::new();
            inline_text(element, &mut inline);
            collapse_whitespace(&inline)
        } else {
            parts.join(" ")
        };
        let repeat = element
            .attr("number-columns-repeated")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 256);
        for _ in 0..repeat {
            cells.push(text.clone());
        }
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

fn walk(element: &Element, kind: Kind, out: &mut Vec<String>, slide: &mut usize) {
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
                collect_table(element, out);
                return;
            }
        }
        Kind::Spreadsheet => {
            if element.local() == "table" {
                collect_table(element, out);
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
        }
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            walk(child, kind, out, slide);
        }
    }
}

pub(super) fn extract(data: &[u8], extension: &str) -> Result<String, ExtractionError> {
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
    walk(&root, kind, &mut out, &mut slide);
    while out.last().is_some_and(|line| line.is_empty()) {
        out.pop();
    }
    if out.iter().all(|line| line.trim().is_empty()) {
        return Err(extraction_error(format!(
            "{kind_name} contains no extractable text"
        )));
    }
    let mut text = out.join("\n");
    text.push('\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_compiles_with_shared_parent_types() {
        let _ = std::mem::size_of::<Node>();
    }
}
