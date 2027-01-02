//! Pure-Rust PPTX/PPTM/PPSX/PPSM slide text extraction from the OOXML
//! presentation package.

use super::{Element, ExtractionError, Node, ZipArchive, extraction_error, parse_xml};

const MAX_SLIDES: usize = 1_000;

pub(super) struct PptxExtraction {
    pub text: String,
    pub slides: usize,
    pub truncated: bool,
}

fn slide_number(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("ppt/slides/slide")?;
    let digits = rest.strip_suffix(".xml")?;
    if digits.is_empty() || !digits.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn collect_text(element: &Element, out: &mut String) {
    for child in &element.children {
        match child {
            Node::Text(text) => out.push_str(text),
            Node::Element(child) => match child.local() {
                "br" => out.push('\n'),
                "tab" => out.push('\t'),
                "t" => out.push_str(&child.text()),
                _ => collect_text(child, out),
            },
        }
    }
}

fn slide_text(xml: &[u8]) -> Result<String, ExtractionError> {
    let root = parse_xml(xml, "slide")?;
    let mut out = String::new();
    let mut paragraphs = Vec::new();
    collect_paragraphs(&root, &mut paragraphs);
    for paragraph in paragraphs {
        let mut text = String::new();
        collect_text(paragraph, &mut text);
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(trimmed);
        }
    }
    Ok(out)
}

fn collect_paragraphs<'a>(element: &'a Element, out: &mut Vec<&'a Element>) {
    if element.local() == "p" {
        out.push(element);
        return;
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_paragraphs(child, out);
        }
    }
}

pub(super) fn extract(data: &[u8]) -> Result<PptxExtraction, ExtractionError> {
    let archive = ZipArchive::open(data, "PPTX")?;
    let mut slides: Vec<(usize, String)> = archive
        .entries
        .keys()
        .filter_map(|name| slide_number(name).map(|number| (number, name.clone())))
        .collect();
    slides.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    if slides.is_empty() {
        return Err(extraction_error("PPTX contains no slides"));
    }
    let mut out = Vec::new();
    let mut extracted = 0usize;
    let truncated = slides.len() > MAX_SLIDES;
    for (number, name) in slides.into_iter().take(MAX_SLIDES) {
        let xml = archive.read(&name, "PPTX")?;
        let text = slide_text(&xml)?;
        if text.is_empty() {
            continue;
        }
        extracted += 1;
        out.push(format!("# ── Slide {number} ──"));
        out.extend(text.lines().map(str::to_owned));
        out.push(String::new());
    }
    if extracted == 0 {
        return Err(extraction_error("PPTX contains no extractable text"));
    }
    while out.last().is_some_and(|line| line.is_empty()) {
        out.pop();
    }
    let mut text = out.join("\n");
    if truncated {
        text.push_str("\n\n… [PPTX extraction truncated at the bounded slide limit]");
    }
    text.push('\n');
    Ok(PptxExtraction {
        text,
        slides: extracted,
        truncated,
    })
}
