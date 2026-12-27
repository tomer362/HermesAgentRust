//! Pure-Rust EPUB extraction: container.xml → OPF spine → XHTML chapters.

use std::collections::BTreeMap;

use super::{
    Element, ExtractionError, Node, ZipArchive, decode_entities, extraction_error, normalize_posix,
    parse_xml,
};

const MAX_EPUB_CHAPTERS: usize = 500;
const MAX_EPUB_CHARS: usize = 8 * 1024 * 1024;

pub(super) struct EpubExtraction {
    pub text: String,
    pub chapters: usize,
    pub truncated: bool,
}

fn find_element<'a>(element: &'a Element, local: &str) -> Option<&'a Element> {
    if element.local() == local {
        return Some(element);
    }
    for child in &element.children {
        if let Node::Element(child) = child
            && let Some(found) = find_element(child, local)
        {
            return Some(found);
        }
    }
    None
}

fn collect_elements<'a>(element: &'a Element, local: &str, out: &mut Vec<&'a Element>) {
    if element.local() == local {
        out.push(element);
    }
    for child in &element.children {
        if let Node::Element(child) = child {
            collect_elements(child, local, out);
        }
    }
}

fn join_href(base_dir: &str, href: &str) -> String {
    let href = href.split('#').next().unwrap_or(href);
    let href = href.replace("%20", " ");
    if href.starts_with('/') {
        normalize_posix(href.trim_start_matches('/'))
    } else if base_dir.is_empty() {
        normalize_posix(&href)
    } else {
        normalize_posix(&format!("{base_dir}/{href}"))
    }
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for character in text.chars() {
        if character.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(character);
        }
    }
    out
}

fn image_placeholder(element: &Element) -> Option<String> {
    let alt = element
        .attr("alt")
        .or_else(|| element.attr("title"))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match alt {
        Some(alt) => {
            let shortened: String = alt.chars().take(200).collect();
            Some(format!("[Image: {shortened}]"))
        }
        None => Some("[Image]".to_owned()),
    }
}

fn xhtml_walk(element: &Element, out: &mut String) {
    match element.local() {
        "head" | "script" | "style" | "svg" | "title" => return,
        "br" => {
            out.push('\n');
            return;
        }
        "hr" => {
            out.push('\n');
            return;
        }
        "img" => {
            if let Some(placeholder) = image_placeholder(element) {
                out.push_str(&placeholder);
            }
            return;
        }
        "td" | "th" => {
            for child in &element.children {
                if let Node::Element(child) = child {
                    xhtml_walk(child, out);
                } else if let Node::Text(text) = child {
                    out.push_str(text);
                }
            }
            out.push('\t');
            return;
        }
        "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "tr" | "blockquote"
        | "section" | "article" | "pre" | "figcaption" | "dt" | "dd" => {
            out.push('\n');
            for child in &element.children {
                match child {
                    Node::Text(text) => out.push_str(text),
                    Node::Element(child) => xhtml_walk(child, out),
                }
            }
            out.push('\n');
            return;
        }
        _ => {}
    }
    for child in &element.children {
        match child {
            Node::Text(text) => out.push_str(text),
            Node::Element(child) => xhtml_walk(child, out),
        }
    }
}

fn strip_markup_fallback(source: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for character in source.chars() {
        match character {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push('\n');
            }
            _ if !in_tag => out.push(character),
            _ => {}
        }
    }
    out
}

fn normalize_extracted(raw: &str) -> String {
    let mut lines = Vec::new();
    for line in raw.lines() {
        let cleaned = collapse_whitespace(line);
        if cleaned.is_empty() {
            continue;
        }
        lines.push(cleaned);
    }
    lines.join("\n")
}

fn chapter_text(source: &[u8]) -> String {
    let decoded = String::from_utf8_lossy(source);
    let stripped = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    if let Ok(root) = parse_xml(stripped.as_bytes(), "chapter") {
        let mut out = String::new();
        xhtml_walk(&root, &mut out);
        let normalized = normalize_extracted(&out);
        return normalized.chars().take(MAX_EPUB_CHARS).collect();
    }
    // Strip tags before decoding entities so escaped markup (&lt;p&gt;) stays
    // visible as text rather than being dropped as markup.
    let fallback = normalize_extracted(&decode_entities(&strip_markup_fallback(stripped)));
    fallback.chars().take(MAX_EPUB_CHARS).collect()
}

pub(super) fn extract(data: &[u8]) -> Result<EpubExtraction, ExtractionError> {
    let archive = ZipArchive::open(data, "EPUB")?;
    let container = archive.read("META-INF/container.xml", "EPUB").ok();
    let mut opf_path = None;
    if let Some(container) = container
        && let Ok(root) = parse_xml(&container, "META-INF/container.xml")
        && let Some(rootfile) = find_element(&root, "rootfile")
    {
        opf_path = rootfile.attr("full-path").map(str::to_owned);
    }
    let opf_path = match opf_path {
        Some(path) if !path.is_empty() => path,
        _ => archive
            .entries
            .keys()
            .find(|name| name.to_ascii_lowercase().ends_with(".opf"))
            .cloned()
            .ok_or_else(|| extraction_error("Not a valid EPUB: missing package document (.opf)"))?,
    };
    let opf_bytes = archive.read(&opf_path, "EPUB")?;
    let opf = parse_xml(&opf_bytes, &opf_path)?;
    let mut manifest: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut items = Vec::new();
    collect_elements(&opf, "item", &mut items);
    for item in items {
        let (Some(id), Some(href)) = (item.attr("id"), item.attr("href")) else {
            continue;
        };
        manifest.insert(
            id.to_owned(),
            (
                href.to_owned(),
                item.attr("media-type").unwrap_or("").to_owned(),
            ),
        );
    }
    let mut spine_refs = Vec::new();
    let mut itemrefs = Vec::new();
    collect_elements(&opf, "itemref", &mut itemrefs);
    for itemref in itemrefs {
        if let Some(idref) = itemref.attr("idref") {
            spine_refs.push(idref.to_owned());
        }
    }
    let mut chapters: Vec<String> = Vec::new();
    for idref in &spine_refs {
        if let Some((href, _)) = manifest.get(idref) {
            chapters.push(href.clone());
        }
    }
    if chapters.is_empty() {
        for (href, media_type) in manifest.values() {
            if media_type.to_ascii_lowercase().contains("xhtml")
                || href.to_ascii_lowercase().ends_with(".xhtml")
                || href.to_ascii_lowercase().ends_with(".html")
                || href.to_ascii_lowercase().ends_with(".htm")
            {
                chapters.push(href.clone());
            }
        }
    }
    let base_dir = match opf_path.rsplit_once('/') {
        Some((directory, _)) => directory.to_owned(),
        None => String::new(),
    };
    let mut rendered = Vec::new();
    let mut chars = 0usize;
    let mut truncated = chapters.len() > MAX_EPUB_CHAPTERS;
    let mut extracted_chapters = 0usize;
    for (index, href) in chapters.iter().take(MAX_EPUB_CHAPTERS).enumerate() {
        let path = join_href(&base_dir, href);
        let Ok(bytes) = archive.read(&path, "EPUB") else {
            continue;
        };
        let text = chapter_text(&bytes);
        if text.is_empty() {
            continue;
        }
        extracted_chapters += 1;
        let block = format!("# ── Chapter {} ──\n{text}", index + 1);
        let remaining = MAX_EPUB_CHARS.saturating_sub(chars);
        if block.chars().count() > remaining {
            if remaining > 0 {
                let partial: String = block.chars().take(remaining).collect();
                rendered.push(partial);
            }
            truncated = true;
            break;
        }
        chars += block.chars().count() + 2;
        rendered.push(block);
    }
    if rendered.is_empty() {
        return Err(extraction_error("EPUB contains no extractable text"));
    }
    let mut text = rendered.join("\n\n");
    if truncated {
        text.push_str("\n\n… [EPUB extraction truncated at the bounded output limit]");
    }
    text.push('\n');
    Ok(EpubExtraction {
        text,
        chapters: extracted_chapters,
        truncated,
    })
}
