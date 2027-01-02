#![forbid(unsafe_code)]

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use hermes_tools::documents::{
    DocumentConverter, ExtractionError, ExtractionOptions, OcrProvider, OcrRequest,
    extract_document, extract_document_bytes, extract_document_with_options,
    is_binary_document_path, is_convertible_document, is_extractable_document,
};
use hermes_tools::workspace::Workspace;
use hermes_tools::{read_file, search_files, write_file};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _temporary: TempDir,
    project: PathBuf,
    workspace: Arc<Workspace>,
}

fn fixture() -> Fixture {
    let temporary = tempfile::tempdir().unwrap();
    let project = temporary.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let workspace = Arc::new(Workspace::open(&project, &temporary.path().join("state")).unwrap());
    Fixture {
        _temporary: temporary,
        project,
        workspace,
    }
}

async fn read(workspace: &Arc<Workspace>, path: &str) -> Value {
    let raw = read_file::invoke(Arc::clone(workspace), &json!({"path": path}))
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn read_mode(workspace: &Arc<Workspace>, path: &str, programmatic: bool) -> Value {
    let raw =
        read_file::invoke_with_mode(Arc::clone(workspace), &json!({"path": path}), programmatic)
            .await
            .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn search(workspace: &Arc<Workspace>, arguments: Value, programmatic: bool) -> Value {
    let raw = search_files::invoke_with_mode(Arc::clone(workspace), &arguments, programmatic)
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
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

fn compress(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn pdf_pages(pages: &[&str], compress_streams: bool) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(b"%PDF-1.4\n");
    data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
    let kids: Vec<String> = (0..pages.len())
        .map(|index| format!("{} 0 R", 3 + index * 2))
        .collect();
    data.extend_from_slice(
        format!(
            "2 0 obj << /Type /Pages /Kids [{}] /Count {} >> endobj\n",
            kids.join(" "),
            pages.len()
        )
        .as_bytes(),
    );
    for index in 0..pages.len() {
        let page_obj = 3 + index * 2;
        let content_obj = 4 + index * 2;
        data.extend_from_slice(
            format!(
                "{page_obj} 0 obj << /Type /Page /Parent 2 0 R /Resources << /Font << /F1 {} 0 R >> >> /Contents {content_obj} 0 R >> endobj\n",
                3 + pages.len() * 2 + index
            )
            .as_bytes(),
        );
    }
    // Font objects are only needed for IDs; the parser falls back to WinAnsi.
    for (index, page_text) in pages.iter().enumerate() {
        let content_obj = 4 + index * 2;
        let content = format!(
            "BT /F1 12 Tf 72 720 Td ({}) Tj ET",
            page_text.replace('(', "\\(").replace(')', "\\)")
        );
        if compress_streams {
            let packed = compress(content.as_bytes());
            data.extend_from_slice(
                format!(
                    "{content_obj} 0 obj << /Length {} /Filter /FlateDecode >> stream\n",
                    packed.len()
                )
                .as_bytes(),
            );
            data.extend_from_slice(&packed);
            data.extend_from_slice(b"\nendstream endobj\n");
        } else {
            data.extend_from_slice(
                format!(
                    "{content_obj} 0 obj << /Length {} >> stream\n{content}\nendstream endobj\n",
                    content.len()
                )
                .as_bytes(),
            );
        }
    }
    data.extend_from_slice(b"%%EOF\n");
    data
}

fn rtf_document(body: &str) -> Vec<u8> {
    format!("{{\\rtf1\\ansi\\deff0{{\\fonttbl{{\\f0 Arial;}}}}{body}}}").into_bytes()
}

fn odt_document() -> Vec<u8> {
    let content = br#"<?xml version="1.0"?>
<office:document-content xmlns:office="u" xmlns:text="u" xmlns:table="u">
<office:body><office:text>
<text:h>Heading One</text:h>
<text:p>First <text:s text:c="2"/>paragraph</text:p>
<table:table table:name="T"><table:table-row>
<table:table-cell><text:p>Cell A</text:p></table:table-cell>
<table:table-cell><text:p>Cell B</text:p></table:table-cell>
</table:table-row></table:table>
</office:text></office:body></office:document-content>"#;
    stored_zip(&[
        ("mimetype", b"application/vnd.oasis.opendocument.text"),
        ("content.xml", content),
    ])
}

fn ods_document() -> Vec<u8> {
    let content = br#"<?xml version="1.0"?>
<office:document-content xmlns:office="u" xmlns:text="u" xmlns:table="u">
<office:body><office:spreadsheet>
<table:table table:name="Data"><table:table-row>
<table:table-cell><text:p>Name</text:p></table:table-cell>
<table:table-cell><text:p>Score</text:p></table:table-cell>
</table:table-row><table:table-row>
<table:table-cell><text:p>Alice</text:p></table:table-cell>
<table:table-cell><text:p>95</text:p></table:table-cell>
</table:table-row></table:table>
</office:spreadsheet></office:body></office:document-content>"#;
    stored_zip(&[("content.xml", content)])
}

fn odp_document() -> Vec<u8> {
    let content = br#"<?xml version="1.0"?>
<office:document-content xmlns:office="u" xmlns:text="u" xmlns:draw="u">
<office:body><office:presentation>
<draw:page draw:name="Intro"><draw:frame><text:p>Slideshow body</text:p></draw:frame></draw:page>
</office:presentation></office:body></office:document-content>"#;
    stored_zip(&[("content.xml", content)])
}

fn epub_document() -> Vec<u8> {
    let container = br#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
<manifest>
<item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
<item id="c2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
</manifest>
<spine><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#;
    let ch1 = br#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml"><head><title>Hidden</title><style>p{}</style></head>
<body><h1>Chapter One</h1><p>First electronic book text.</p></body></html>"#;
    let ch2 = br#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Second chapter body.</p></body></html>"#;
    stored_zip(&[
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf),
        ("OEBPS/ch1.xhtml", ch1),
        ("OEBPS/ch2.xhtml", ch2),
    ])
}

fn pptx_document() -> Vec<u8> {
    let slide1 = br#"<?xml version="1.0"?>
<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody>
<a:p><a:r><a:t>Quarterly deck</a:t></a:r></a:p>
<a:p><a:r><a:t>Revenue up</a:t></a:r></a:p>
</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    let slide2 = br#"<?xml version="1.0"?>
<p:sld xmlns:p="p" xmlns:a="a"><p:cSld><p:spTree><p:sp><p:txBody>
<a:p><a:r><a:t>Closing slide</a:t></a:r></a:p>
</p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
    stored_zip(&[
        ("ppt/slides/slide1.xml", slide1),
        ("ppt/slides/slide2.xml", slide2),
    ])
}

fn push_le16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}
fn push_le32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn push_le64(data: &mut [u8], offset: usize, value: u64) {
    data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn compound_file(streams: &[(&str, Vec<u8>)]) -> Vec<u8> {
    const SECTOR: usize = 512;
    let mut starts = Vec::new();
    let mut counts = Vec::new();
    let mut next_sector = 2u32;
    for (_, data) in streams {
        assert!(
            data.len() >= 4096,
            "fixture streams must use regular sectors"
        );
        let count = data.len().div_ceil(SECTOR);
        starts.push(next_sector);
        counts.push(count);
        next_sector += count as u32;
    }
    let mut fat = vec![0xffff_ffffu32; SECTOR / 4];
    fat[0] = 0xffff_fffd;
    fat[1] = 0xffff_fffe;
    for (start, count) in starts.iter().zip(&counts) {
        for index in 0..*count {
            let sector = *start as usize + index;
            fat[sector] = if index + 1 < *count {
                (sector + 1) as u32
            } else {
                0xffff_fffe
            };
        }
    }
    let mut directory = vec![0u8; SECTOR];
    let write_entry =
        |directory: &mut [u8], slot: usize, name: &str, kind: u8, start: u32, size: u64| {
            let entry = &mut directory[slot * 128..slot * 128 + 128];
            let mut offset = 0;
            for unit in name.encode_utf16().chain(std::iter::once(0)) {
                entry[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
                offset += 2;
            }
            let name_len = (name.encode_utf16().count() + 1) * 2;
            push_le16(entry, 0x40, name_len as u16);
            entry[0x42] = kind;
            entry[0x43] = 1;
            for field in [0x44usize, 0x48, 0x4c] {
                push_le32(entry, field, 0xffff_ffff);
            }
            push_le32(entry, 0x74, start);
            push_le64(entry, 0x78, size);
        };
    write_entry(&mut directory, 0, "Root Entry", 5, 0xffff_fffe, 0);
    for (slot, ((name, data), start)) in streams.iter().zip(&starts).enumerate() {
        write_entry(&mut directory, slot + 1, name, 2, *start, data.len() as u64);
    }
    let mut out = vec![0u8; SECTOR];
    out[..8].copy_from_slice(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1");
    push_le16(&mut out, 0x18, 0x003e);
    push_le16(&mut out, 0x1a, 0x0003);
    push_le16(&mut out, 0x1c, 0xfffe);
    push_le16(&mut out, 0x1e, 9);
    push_le16(&mut out, 0x20, 6);
    push_le32(&mut out, 0x2c, 1);
    push_le32(&mut out, 0x30, 1);
    push_le32(&mut out, 0x38, 4096);
    push_le32(&mut out, 0x3c, 0xffff_fffe);
    push_le32(&mut out, 0x40, 0);
    push_le32(&mut out, 0x44, 0xffff_fffe);
    push_le32(&mut out, 0x48, 0);
    push_le32(&mut out, 0x4c, 0);
    for index in 1..109 {
        push_le32(&mut out, 0x4c + index * 4, 0xffff_ffff);
    }
    for entry in fat {
        out.extend_from_slice(&entry.to_le_bytes());
    }
    out.extend_from_slice(&directory);
    for (_, data) in streams {
        let mut padded = data.clone();
        let target = padded.len().div_ceil(SECTOR) * SECTOR;
        padded.resize(target, 0);
        out.extend_from_slice(&padded);
    }
    out
}

fn doc_document(text: &str) -> Vec<u8> {
    let mut word = vec![0u8; 4096];
    push_le16(&mut word, 0, 0xa5ec);
    push_le16(&mut word, 0x0a, 0x0200);
    push_le16(&mut word, 0x20, 14);
    push_le16(&mut word, 0x3e, 22);
    push_le16(&mut word, 0x96, 0x005d);
    let text_offset = 0x400usize;
    word[text_offset..text_offset + text.len()].copy_from_slice(text.as_bytes());
    let mut table = vec![0u8; 4096];
    let mut clx = Vec::new();
    clx.push(0x02);
    let plc_len = 12usize + 4;
    clx.extend_from_slice(&(plc_len as u32).to_le_bytes());
    clx.extend_from_slice(&0u32.to_le_bytes());
    clx.extend_from_slice(&(text.len() as u32).to_le_bytes());
    clx.extend_from_slice(&[0, 0]);
    let fc = ((text_offset as u32) * 2) | 0x4000_0000;
    clx.extend_from_slice(&fc.to_le_bytes());
    clx.extend_from_slice(&[0, 0]);
    table[..clx.len()].copy_from_slice(&clx);
    push_le32(&mut word, 0x1a2, 0);
    push_le32(&mut word, 0x1a6, clx.len() as u32);
    compound_file(&[("WordDocument", word), ("1Table", table)])
}

fn ppt_document(text: &str) -> Vec<u8> {
    let mut stream = vec![0u8; 4096];
    let utf16: Vec<u8> = text
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    push_le16(&mut stream, 0, 0);
    push_le16(&mut stream, 2, 0x0fa0);
    push_le32(&mut stream, 4, utf16.len() as u32);
    stream[8..8 + utf16.len()].copy_from_slice(&utf16);
    compound_file(&[("PowerPoint Document", stream)])
}

fn xls_document(strings: &[&str]) -> Vec<u8> {
    let mut stream = vec![0u8; 4096];
    let mut position = 0usize;
    let mut record = |stream: &mut [u8], id: u16, body: &[u8]| {
        push_le16(stream, position, id);
        push_le16(stream, position + 2, body.len() as u16);
        stream[position + 4..position + 4 + body.len()].copy_from_slice(body);
        position += 4 + body.len();
    };
    record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
    let mut sst = Vec::new();
    sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    for text in strings {
        sst.extend_from_slice(&(text.len() as u16).to_le_bytes());
        sst.push(0);
        sst.extend_from_slice(text.as_bytes());
    }
    record(&mut stream, 0x00fc, &sst);
    record(&mut stream, 0x000a, &[]);
    compound_file(&[("Workbook", stream)])
}

fn biff_record(out: &mut Vec<u8>, id: u16, body: &[u8]) {
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
}

fn biff_boundsheet(name: &str, offset: u32, visible: bool) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&offset.to_le_bytes());
    body.extend_from_slice(&[if visible { 0 } else { 1 }, 0]); // visibility, worksheet
    body.push(name.len() as u8);
    body.push(0); // compressed unicode name
    body.extend_from_slice(name.as_bytes());
    let mut out = Vec::new();
    biff_record(&mut out, 0x0085, &body);
    out
}

fn biff_labelsst(out: &mut Vec<u8>, row: u16, col: u16, index: u32) {
    let mut body = Vec::new();
    body.extend_from_slice(&row.to_le_bytes());
    body.extend_from_slice(&col.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&index.to_le_bytes());
    biff_record(out, 0x00fd, &body);
}

fn biff_number(out: &mut Vec<u8>, row: u16, col: u16, value: f64) {
    let mut body = Vec::new();
    body.extend_from_slice(&row.to_le_bytes());
    body.extend_from_slice(&col.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&value.to_bits().to_le_bytes());
    biff_record(out, 0x0203, &body);
}

fn biff_rk(out: &mut Vec<u8>, row: u16, col: u16, value: i32) {
    let mut body = Vec::new();
    body.extend_from_slice(&row.to_le_bytes());
    body.extend_from_slice(&col.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    let raw = ((value as u32) << 2) | 0x02;
    body.extend_from_slice(&raw.to_le_bytes());
    biff_record(out, 0x027e, &body);
}

fn xls_sheet_grid_document() -> Vec<u8> {
    let strings = ["Name", "Score", "Alice", "Bob", "Secret"];
    let mut sst = Vec::new();
    sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    sst.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    for text in strings {
        sst.extend_from_slice(&(text.len() as u16).to_le_bytes());
        sst.push(0);
        sst.extend_from_slice(text.as_bytes());
    }
    let mut sst_record = Vec::new();
    biff_record(&mut sst_record, 0x00fc, &sst);
    let data_boundsheet = biff_boundsheet("Data", 0, true);
    let hidden_boundsheet = biff_boundsheet("Hidden", 0, false);
    let globals_bof_len = 8usize;
    let globals_eof_len = 4usize;
    let data_start = globals_bof_len
        + data_boundsheet.len()
        + hidden_boundsheet.len()
        + sst_record.len()
        + globals_eof_len;
    let mut data_sheet = Vec::new();
    biff_record(&mut data_sheet, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
    biff_labelsst(&mut data_sheet, 0, 0, 0);
    biff_labelsst(&mut data_sheet, 0, 1, 1);
    biff_labelsst(&mut data_sheet, 1, 0, 2);
    biff_number(&mut data_sheet, 1, 1, 95.0);
    biff_labelsst(&mut data_sheet, 2, 0, 3);
    biff_rk(&mut data_sheet, 2, 1, 88);
    biff_record(&mut data_sheet, 0x000a, &[]);
    let hidden_start = data_start + data_sheet.len();

    let mut stream = Vec::new();
    biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x05, 0x00]);
    stream.extend_from_slice(&biff_boundsheet("Data", data_start as u32, true));
    stream.extend_from_slice(&biff_boundsheet("Hidden", hidden_start as u32, false));
    stream.extend_from_slice(&sst_record);
    biff_record(&mut stream, 0x000a, &[]);
    assert_eq!(stream.len(), data_start);
    stream.extend_from_slice(&data_sheet);
    assert_eq!(stream.len(), hidden_start);
    biff_record(&mut stream, 0x0809, &[0x00, 0x06, 0x10, 0x00]);
    biff_labelsst(&mut stream, 0, 0, 4);
    biff_record(&mut stream, 0x000a, &[]);
    stream.resize(4096, 0);
    compound_file(&[("Workbook", stream)])
}

fn pdf_table_image_document(token: &str) -> Vec<u8> {
    let content = format!(
        "BT /F1 10 Tf 1 0 0 1 72 720 Tm (Name) Tj 1 0 0 1 200 720 Tm (Secret) Tj \
         1 0 0 1 72 700 Tm (Alice) Tj 1 0 0 1 200 700 Tm ({token}) Tj ET q /Im1 Do Q"
    );
    let mut data = Vec::new();
    data.extend_from_slice(b"%PDF-1.4\n");
    data.extend_from_slice(b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n");
    data.extend_from_slice(b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n");
    data.extend_from_slice(
        b"3 0 obj << /Type /Page /Parent 2 0 R /Resources << /XObject << /Im1 5 0 R >> >> /Contents 4 0 R >> endobj\n",
    );
    data.extend_from_slice(
        format!(
            "4 0 obj << /Length {} >> stream\n{}\nendstream endobj\n",
            content.len(),
            content
        )
        .as_bytes(),
    );
    data.extend_from_slice(
        b"5 0 obj << /Type /XObject /Subtype /Image /Width 640 /Height 480 /Length 0 >> stream\n\nendstream endobj\n%%EOF\n",
    );
    data
}

struct FakeConverter;
impl DocumentConverter for FakeConverter {
    fn name(&self) -> &str {
        "fake-anydoc"
    }
    fn offline(&self) -> bool {
        false
    }
    fn convert(&self, data: &[u8], _path: &str, format: &str) -> Result<String, ExtractionError> {
        Ok(format!(
            "converted {format}: {}",
            String::from_utf8_lossy(data)
        ))
    }
}

#[tokio::test]
async fn extracts_pdf_text_layers_metadata_and_redaction() {
    let fixture = fixture();
    let token = "ghp_Ab1cAb1cAb1cAb1cAb1c";
    let pdf = pdf_pages(
        &[
            &format!("Quarterly report token {token}"),
            "Second page body text",
        ],
        true,
    );
    std::fs::write(fixture.project.join("report.pdf"), pdf).unwrap();
    std::fs::write(fixture.project.join("broken.pdf"), b"not a pdf").unwrap();
    let result = read(&fixture.workspace, "report.pdf").await;
    assert_eq!(result["extracted_document"], true, "{result}");
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("Quarterly report"), "{content}");
    assert!(content.contains("Second page body text"), "{content}");
    assert!(!content.contains(token), "{content}");
    assert!(content.contains("«redacted:ghp_…»"), "{content}");
    assert_eq!(result["conversion"]["format"], "pdf");
    assert_eq!(result["conversion"]["converter"], "builtin-pdf");
    assert_eq!(result["conversion"]["offline"], true);
    assert_eq!(result["conversion"]["pages"], 2);
    assert_eq!(result["conversion"]["empty_pages"], 0);

    let malformed = read(&fixture.workspace, "broken.pdf").await;
    let error = malformed["error"].as_str().unwrap();
    assert!(error.contains("document extraction failed"), "{error}");
    assert!(error.contains("Not a valid PDF"), "{error}");
    assert_eq!(malformed["conversion"]["converter"], "unavailable");
    assert_eq!(malformed["conversion"]["offline"], true);
    assert!(
        malformed["conversion"]["notices"]
            .as_array()
            .is_some_and(|notices| !notices.is_empty()),
        "{malformed}"
    );

    let encrypted = b"%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [] /Count 0 >> endobj\ntrailer << /Root 1 0 R /Encrypt 3 0 R >>\n";
    let error = extract_document_bytes(encrypted, "secret.pdf").unwrap_err();
    assert!(error.to_string().contains("encrypted"));
}

#[tokio::test]
async fn pdf_coverage_warnings_flag_scanned_pages_and_gaps() {
    let fixture = fixture();
    let mostly_scanned = pdf_pages(
        &[
            "Section One: Bylaws of the Corporation",
            "",
            "",
            "Section Two: Budget details",
            "",
            "",
        ],
        false,
    );
    std::fs::write(fixture.project.join("scan.pdf"), mostly_scanned).unwrap();
    let result = read(&fixture.workspace, "scan.pdf").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("EXTRACTION COVERAGE WARNING"), "{content}");
    assert!(content.contains("4 of 6 pages"), "{content}");
    assert!(content.contains("pages 2-3"), "{content}");
    assert!(content.contains("pages 5-6"), "{content}");
    assert!(content.contains("pdftoppm"), "{content}");
    assert_eq!(result["conversion"]["empty_pages"], 4);

    let all_blank = pdf_pages(&["", ""], false);
    std::fs::write(fixture.project.join("blank.pdf"), all_blank).unwrap();
    let result = read(&fixture.workspace, "blank.pdf").await;
    assert!(
        result["content"].as_str().unwrap().contains("NEEDS OCR"),
        "{result}"
    );
    assert_eq!(result["conversion"]["empty_pages"], 2);
}

#[tokio::test]
async fn extracts_offline_rtf_odf_epub_pptx_and_legacy_office() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("letter.rtf"),
        rtf_document("{\\b Bold title}\\par plain body"),
    )
    .unwrap();
    let result = read(&fixture.workspace, "letter.rtf").await;
    assert_eq!(result["extracted_document"], true, "{result}");
    assert!(result["content"].as_str().unwrap().contains("Bold title"));
    assert!(result["content"].as_str().unwrap().contains("plain body"));
    assert_eq!(result["conversion"]["converter"], "builtin-rtf");
    assert_eq!(result["conversion"]["offline"], true);

    std::fs::write(fixture.project.join("doc.odt"), odt_document()).unwrap();
    let result = read(&fixture.workspace, "doc.odt").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("Heading One"), "{content}");
    assert!(content.contains("First   paragraph"), "{content}");
    assert!(content.contains("Cell A\tCell B"), "{content}");
    assert_eq!(result["conversion"]["converter"], "builtin-odf");

    std::fs::write(fixture.project.join("sheet.ods"), ods_document()).unwrap();
    let result = read(&fixture.workspace, "sheet.ods").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("# ── Sheet: Data ──"), "{content}");
    assert!(content.contains("Name\tScore"), "{content}");
    assert!(content.contains("Alice\t95"), "{content}");

    std::fs::write(fixture.project.join("talk.odp"), odp_document()).unwrap();
    let result = read(&fixture.workspace, "talk.odp").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("Slide 1: Intro"), "{content}");
    assert!(content.contains("Slideshow body"), "{content}");

    std::fs::write(fixture.project.join("book.epub"), epub_document()).unwrap();
    let result = read(&fixture.workspace, "book.epub").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("First electronic book text."), "{content}");
    assert!(content.contains("Second chapter body."), "{content}");
    assert!(content.find("Chapter One").unwrap() < content.find("Second chapter body.").unwrap());
    assert!(!content.contains("Hidden"), "{content}");
    assert_eq!(result["conversion"]["converter"], "builtin-epub");

    std::fs::write(fixture.project.join("deck.pptx"), pptx_document()).unwrap();
    let result = read(&fixture.workspace, "deck.pptx").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("# ── Slide 1 ──"), "{content}");
    assert!(content.contains("Quarterly deck"), "{content}");
    assert!(content.contains("# ── Slide 2 ──"), "{content}");
    assert!(content.contains("Closing slide"), "{content}");
    assert_eq!(result["conversion"]["converter"], "builtin-ooxml");

    std::fs::write(
        fixture.project.join("legacy.doc"),
        doc_document("Hello from Word"),
    )
    .unwrap();
    let result = read(&fixture.workspace, "legacy.doc").await;
    assert_eq!(result["extracted_document"], true, "{result}");
    assert!(
        result["content"]
            .as_str()
            .unwrap()
            .contains("Hello from Word"),
        "{result}"
    );
    assert_eq!(result["conversion"]["converter"], "builtin-legacy-office");

    std::fs::write(
        fixture.project.join("legacy.xls"),
        xls_document(&["Alpha", "Beta"]),
    )
    .unwrap();
    let result = read(&fixture.workspace, "legacy.xls").await;
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("Alpha"), "{content}");
    assert!(content.contains("Beta"), "{content}");

    std::fs::write(
        fixture.project.join("legacy.ppt"),
        ppt_document("Slide body"),
    )
    .unwrap();
    let result = read(&fixture.workspace, "legacy.ppt").await;
    assert!(
        result["content"].as_str().unwrap().contains("Slide body"),
        "{result}"
    );
    assert!(
        extract_document_bytes(&doc_document("bad"), "bad.odt")
            .unwrap_err()
            .to_string()
            .contains("Not a valid ODT")
    );
    assert!(extract_document_bytes(b"not ole", "broken.doc").is_err());
}

#[test]
fn converter_seam_and_unavailable_legacy_errors_are_offline_and_clear() {
    assert!(is_extractable_document("a.pdf"));
    assert!(is_extractable_document("a.odt"));
    assert!(is_extractable_document("a.rtf"));
    assert!(is_extractable_document("a.epub"));
    assert!(is_extractable_document("a.docx"));
    assert!(is_convertible_document("a.xlsb"));
    assert!(is_binary_document_path("a.pdf"));
    assert!(!is_extractable_document("a.xlsb"));

    let error = extract_document_bytes(b"payload", "data.xlsb").unwrap_err();
    assert!(error.to_string().contains("optional anydoc converter"));
    assert!(error.to_string().contains("offline"));
    let converted = extract_document(b"payload", "data.xlsb", Some(&FakeConverter)).unwrap();
    assert_eq!(converted.text, "converted xlsb: payload\n");
    assert_eq!(converted.metadata.converter, "fake-anydoc");
    assert!(!converted.metadata.offline);
    assert!(
        converted
            .metadata
            .notices
            .iter()
            .any(|notice| notice.contains("online capability")),
        "{:?}",
        converted.metadata.notices
    );
    let converted_pdf = extract_document(b"%PDF-1.4\n", "fake.pdf", Some(&FakeConverter)).unwrap();
    assert_eq!(converted_pdf.text, "converted pdf: %PDF-1.4\n");
    assert_eq!(converted_pdf.metadata.converter, "fake-anydoc");
}

struct FakeOcr {
    seen: std::sync::Mutex<Vec<(String, Vec<usize>)>>,
    result: Result<String, ExtractionError>,
}

impl OcrProvider for FakeOcr {
    fn name(&self) -> &str {
        "fixture-ocr"
    }
    fn recognize(&self, request: &OcrRequest<'_>) -> Result<String, ExtractionError> {
        self.seen
            .lock()
            .unwrap()
            .push((request.path.to_owned(), request.pages.to_vec()));
        self.result.clone()
    }
}

#[test]
fn ocr_seam_handles_blank_and_partial_scanned_pdf_pages() {
    let blank = FakeOcr {
        seen: std::sync::Mutex::new(Vec::new()),
        result: Ok("Recovered scanned text".to_owned()),
    };
    let document = extract_document_with_options(
        &pdf_pages(&["", ""], false),
        "scan.pdf",
        ExtractionOptions {
            converter: None,
            ocr: Some(&blank),
        },
    )
    .unwrap();
    assert_eq!(document.text, "Recovered scanned text\n");
    assert!(document.metadata.notices.iter().any(|notice| {
        notice.contains("OCR provider 'fixture-ocr' transcribed 2 scanned PDF page")
    }));
    assert_eq!(
        *blank.seen.lock().unwrap(),
        vec![("scan.pdf".to_owned(), vec![1, 2])]
    );

    let partial = FakeOcr {
        seen: std::sync::Mutex::new(Vec::new()),
        result: Ok("Second page recovered".to_owned()),
    };
    let document = extract_document_with_options(
        &pdf_pages(&["Visible first page body text", ""], false),
        "partial.pdf",
        ExtractionOptions {
            converter: None,
            ocr: Some(&partial),
        },
    )
    .unwrap();
    assert!(document.text.contains("Visible first page body text"));
    assert!(document.text.contains("# ── OCR: page(s) 2 ──"));
    assert!(document.text.contains("Second page recovered"));
    assert_eq!(
        *partial.seen.lock().unwrap(),
        vec![("partial.pdf".to_owned(), vec![2])]
    );
}

#[tokio::test]
async fn read_file_surfaces_unavailable_converter_metadata() {
    let fixture = fixture();
    std::fs::write(fixture.project.join("binary.xlsb"), b"\x00\x01").unwrap();
    let result = read(&fixture.workspace, "binary.xlsb").await;
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("document extraction failed"), "{error}");
    assert!(error.contains("optional anydoc converter"), "{error}");
    assert_eq!(result["conversion"]["converter"], "unavailable");
    assert_eq!(result["conversion"]["offline"], true);
    assert!(
        result["conversion"]["notices"]
            .as_array()
            .is_some_and(|notices| !notices.is_empty()),
        "{result}"
    );
}

#[tokio::test]
async fn search_files_searches_extracted_documents() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("report.rtf"),
        rtf_document("Quarterly summary text\\par second line"),
    )
    .unwrap();
    let docx = stored_zip(&[(
        "word/document.xml",
        br#"<w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Quarterly results in DOCX</w:t></w:r></w:p></w:body></w:document>"#,
    )]);
    std::fs::write(fixture.project.join("notes.docx"), docx).unwrap();
    std::fs::write(fixture.project.join("plain.txt"), "nothing here\n").unwrap();

    let result = search(
        &fixture.workspace,
        json!({"pattern": "Quarterly", "target": "content"}),
        false,
    )
    .await;
    assert_eq!(result["total_count"], 2, "{result}");
    let matches = result["matches"].as_array().unwrap();
    let mut paths: Vec<String> = matches
        .iter()
        .map(|row| {
            Path::new(row["path"].as_str().unwrap())
                .components()
                .filter_map(|component| match component {
                    Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("/")
        })
        .collect();
    paths.sort();
    assert_eq!(paths, ["notes.docx", "report.rtf"]);
    assert!(matches.iter().any(|row| {
        row["content"]
            .as_str()
            .unwrap()
            .contains("Quarterly results in DOCX")
    }));

    let count = search(
        &fixture.workspace,
        json!({"pattern": "Quarterly", "output_mode": "count"}),
        false,
    )
    .await;
    assert_eq!(count["total_count"], 2);
    assert_eq!(count["counts"].as_object().unwrap().len(), 2);

    let files = search(
        &fixture.workspace,
        json!({"pattern": "Quarterly", "output_mode": "files_only"}),
        false,
    )
    .await;
    assert_eq!(files["total_count"], 2);
    assert_eq!(files["files"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn programmatic_read_modes_expose_text_and_structured_entries() {
    let fixture = fixture();
    let source: String = (0..1500)
        .map(|index| format!("value_{index} = {index} {}\n", "x".repeat(60)))
        .collect();
    std::fs::write(fixture.project.join("mod.py"), &source).unwrap();
    std::fs::write(fixture.project.join("empty.txt"), "").unwrap();

    let model = read_mode(&fixture.workspace, "mod.py", false).await;
    assert!(model.get("text").is_none(), "{model}");
    assert_eq!(model["truncated_by"], "bytes");
    let cell = read_mode(&fixture.workspace, "mod.py", true).await;
    assert_eq!(cell["text"], source.trim_end_matches('\n'));
    assert!(cell.get("truncated_by").is_none(), "{cell}");
    assert_eq!(cell["content"].as_str().unwrap().lines().count(), 1500);
    let empty = read_mode(&fixture.workspace, "empty.txt", true).await;
    assert_eq!(empty["text"], "");

    let result = read_mode(&fixture.workspace, "mod.py", true).await;
    assert!(result["text"].as_str().unwrap().starts_with("value_0 = 0 "));

    let directory = fixture.project.join("listing");
    std::fs::create_dir(&directory).unwrap();
    std::fs::create_dir(directory.join("sub")).unwrap();
    std::fs::write(directory.join("data.json"), "{}\n").unwrap();
    let model = read_mode(&fixture.workspace, "listing", false).await;
    assert!(model.get("entries").is_none(), "{model}");
    let cell = read_mode(&fixture.workspace, "listing", true).await;
    let entries = cell["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["name"], "sub");
    assert_eq!(entries[0]["type"], "dir");
    assert_eq!(entries[1]["name"], "data.json");
    assert_eq!(entries[1]["type"], "file");
    assert_eq!(entries[1]["size"], 3);

    std::fs::write(
        fixture.project.join("doc.rtf"),
        rtf_document("Extracted cell body"),
    )
    .unwrap();
    let cell = read_mode(&fixture.workspace, "doc.rtf", true).await;
    assert_eq!(cell["extracted_document"], true);
    assert_eq!(cell["text"], "Extracted cell body");
    assert_eq!(cell["conversion"]["offline"], true);
}

#[tokio::test]
async fn programmatic_search_returns_ready_match_and_file_lists() {
    let fixture = fixture();
    let source: String = (0..8000)
        .map(|index| format!("value_{index} = {index}\n"))
        .collect();
    std::fs::write(fixture.project.join("mod.py"), source).unwrap();
    let result = search(
        &fixture.workspace,
        json!({"pattern": r"value_\d+ = 7\d?$"}),
        true,
    )
    .await;
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 11);
    assert!(
        matches
            .iter()
            .any(|row| row["line"] == 8 && row["content"] == "value_7 = 7")
    );
    assert!(
        result["matches_text"]
            .as_str()
            .unwrap()
            .contains("value_7 = 7")
    );
    assert!(result.get("complete").is_none(), "{result}");

    let none = search(
        &fixture.workspace,
        json!({"pattern": "no_such_symbol"}),
        true,
    )
    .await;
    assert_eq!(none["matches"], json!([]));
    let files = search(
        &fixture.workspace,
        json!({"pattern": "*.absent", "target": "files"}),
        true,
    )
    .await;
    assert_eq!(files["files"], json!([]));
}

#[tokio::test]
async fn missing_document_names_are_repaired_or_suggested() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("caf\u{00e9}.rtf"),
        rtf_document("variant body"),
    )
    .unwrap();
    let result = read(&fixture.workspace, "cafe\u{0301}.rtf").await;
    assert_eq!(result["extracted_document"], true, "{result}");
    assert!(
        result["content"].as_str().unwrap().contains("variant body"),
        "{result}"
    );
    if let Some(hint) = result["hint"].as_str() {
        assert!(hint.contains("unicode-equivalent"), "{hint}");
    } else {
        #[cfg(not(target_os = "macos"))]
        panic!("expected unicode-equivalent repair note: {result}");
    }

    std::fs::write(
        fixture.project.join("notes.rtf"),
        rtf_document("notes body"),
    )
    .unwrap();
    let missing = read(&fixture.workspace, "note.rtf").await;
    let similar = missing["similar_files"].as_array().unwrap();
    assert!(
        similar
            .iter()
            .any(|path| path.as_str().unwrap().ends_with("notes.rtf")),
        "{similar:?}"
    );
}

#[tokio::test]
async fn write_file_still_refuses_binary_documents_and_new_pdf_is_allowed() {
    let fixture = fixture();
    for name in ["new.rtf", "new.odt", "new.epub", "new.pptx", "new.doc"] {
        let raw = write_file::invoke(
            Arc::clone(&fixture.workspace),
            &json!({"path": name, "content": "text"}),
        )
        .await
        .unwrap();
        let result: Value = serde_json::from_str(&raw).unwrap();
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("binary document"),
            "{name}: {result}"
        );
        assert!(!fixture.project.join(name).exists());
    }
    let pdf = write_file::invoke(
        Arc::clone(&fixture.workspace),
        &json!({"path": "generated.pdf", "content": "%PDF-1.4\n%%EOF\n"}),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&pdf).unwrap();
    assert!(result.get("error").is_none(), "{result}");
}

#[tokio::test]
async fn pdf_tables_images_notices_and_redaction_are_bounded() {
    let fixture = fixture();
    let token = "ghp_Ab1cAb1cAb1cAb1cAb1c";
    std::fs::write(
        fixture.project.join("table.pdf"),
        pdf_table_image_document(token),
    )
    .unwrap();
    let result = read(&fixture.workspace, "table.pdf").await;
    assert_eq!(result["extracted_document"], true, "{result}");
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("| Name | Secret |"), "{content}");
    assert!(content.contains("| Alice |"), "{content}");
    assert!(!content.contains(token), "{content}");
    assert!(content.contains("«redacted:ghp_…»"), "{content}");
    assert!(content.contains("[Image: 640x480]"), "{content}");
    assert_eq!(result["conversion"]["tables"], 1);
    assert_eq!(result["conversion"]["images"], 1);
    assert_eq!(result["conversion"]["offline"], true);
    let notices = result["conversion"]["notices"].as_array().unwrap();
    assert!(
        notices
            .iter()
            .any(|notice| notice.as_str().unwrap().contains("image")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.as_str().unwrap().contains("table")),
        "{notices:?}"
    );

    let found = search(
        &fixture.workspace,
        json!({"pattern": "ghp_", "file_glob": "*.pdf"}),
        true,
    )
    .await;
    assert_eq!(found["total_count"], 1, "{found}");
    assert_eq!(found["documents_searched"], 1, "{found}");
    let matches = found["matches"].as_array().unwrap();
    assert!(!matches[0]["content"].as_str().unwrap().contains(token));
    assert!(
        matches[0]["content"]
            .as_str()
            .unwrap()
            .contains("«redacted:ghp_…»")
    );
}

#[tokio::test]
async fn odf_rtf_epub_and_xls_depth_preserves_bounds_and_metadata() {
    let fixture = fixture();
    let content = br#"<?xml version="1.0"?>
<office:document-content xmlns:office="u" xmlns:text="u" xmlns:table="u">
<office:body><office:text>
<text:p>Intro<text:note><text:note-body><text:p>Hidden note</text:p></text:note-body></text:note></text:p>
<table:table table:name="Grid">
<table:table-row>
<table:table-cell table:number-columns-repeated="2"><text:p>A</text:p></table:table-cell>
<table:covered-table-cell/>
<table:table-cell><text:p>C</text:p></table:table-cell>
</table:table-row>
<table:table-row table:number-rows-repeated="2">
<table:table-cell><text:p>Row</text:p></table:table-cell>
<table:table-cell><text:p>X</text:p></table:table-cell>
</table:table-row>
</table:table>
</office:text></office:body></office:document-content>"#;
    std::fs::write(
        fixture.project.join("grid.odt"),
        stored_zip(&[("content.xml", content)]),
    )
    .unwrap();
    let result = read(&fixture.workspace, "grid.odt").await;
    let text = result["content"].as_str().unwrap();
    assert!(text.contains("# ── Table: Grid ──"), "{text}");
    assert!(text.contains("A\tA\t\tC"), "{text}");
    assert_eq!(text.matches("Row\tX").count(), 2, "{text}");
    assert!(!text.contains("Hidden note"), "{text}");
    assert_eq!(result["conversion"]["tables"], 1);

    let rtf = "{\\rtf1\\ansi\\ansicpg1251\\deff0 \\'c0\\page \\u-10179?\\u-8704? \\_ End}";
    std::fs::write(fixture.project.join("code.rtf"), rtf.as_bytes()).unwrap();
    let result = read(&fixture.workspace, "code.rtf").await;
    let text = result["content"].as_str().unwrap();
    assert!(text.contains('А'), "{text}");
    assert!(text.contains('\u{1f600}'), "{text}");
    assert!(text.contains('\u{2011}'), "{text}");
    assert!(text.contains("End"), "{text}");

    let container = br#"<?xml version="1.0"?>
<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0">
<rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = br#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
<manifest>
<item id="c1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
<item id="c2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
</manifest>
<spine><itemref idref="c1"/><itemref idref="c2"/></spine>
</package>"#;
    let ch1 = br#"<?xml version="1.0"?>
<html xmlns="http://www.w3.org/1999/xhtml"><body><p>Hello <img src="x.png" alt="Figure One"/> world</p></body></html>"#;
    let ch2 = b"<?xml version=\"1.0\"?><html><body><p>Broken &lt;b&gt; &amp; text";
    std::fs::write(
        fixture.project.join("figures.epub"),
        stored_zip(&[
            ("META-INF/container.xml", container),
            ("OEBPS/content.opf", opf),
            ("OEBPS/ch1.xhtml", ch1),
            ("OEBPS/ch2.xhtml", ch2),
        ]),
    )
    .unwrap();
    let result = read(&fixture.workspace, "figures.epub").await;
    let text = result["content"].as_str().unwrap();
    assert!(text.contains("[Image: Figure One]"), "{text}");
    assert!(text.contains("Broken <b> & text"), "{text}");

    std::fs::write(fixture.project.join("grid.xls"), xls_sheet_grid_document()).unwrap();
    let result = read(&fixture.workspace, "grid.xls").await;
    let text = result["content"].as_str().unwrap();
    assert!(text.contains("# ── Sheet: Data ──"), "{text}");
    assert!(text.contains("Name\tScore"), "{text}");
    assert!(text.contains("Alice\t95"), "{text}");
    assert!(text.contains("Bob\t88"), "{text}");
    assert!(!text.contains("Hidden"), "{text}");
    assert!(!text.contains("Secret"), "{text}");
    assert_eq!(result["conversion"]["tables"], 1);

    let doc = doc_document("Before \u{13}HYPERLINK \"x\"\u{14}Shown\u{15} after");
    std::fs::write(fixture.project.join("field.doc"), doc).unwrap();
    let result = read(&fixture.workspace, "field.doc").await;
    let text = result["content"].as_str().unwrap();
    assert!(text.contains("Before Shown after"), "{text}");
    assert!(!text.contains("HYPERLINK"), "{text}");
}

#[tokio::test]
async fn search_reports_document_extraction_counts_skips_and_programmatic_counts() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("good.rtf"),
        rtf_document("Quarterly document needle"),
    )
    .unwrap();
    std::fs::write(fixture.project.join("broken.pdf"), b"not a pdf").unwrap();
    let result = search(
        &fixture.workspace,
        json!({"pattern": "Quarterly", "target": "content"}),
        false,
    )
    .await;
    assert_eq!(result["total_count"], 1, "{result}");
    assert_eq!(result["documents_searched"], 1, "{result}");
    assert_eq!(result["documents_skipped"], 1, "{result}");
    let warning = result["warning"].as_str().unwrap();
    assert!(
        warning.contains("could not be extracted offline"),
        "{warning}"
    );
    assert!(warning.contains("no network conversion"), "{warning}");

    let count = search(
        &fixture.workspace,
        json!({"pattern": "Quarterly", "output_mode": "count"}),
        true,
    )
    .await;
    assert_eq!(count["documents_searched"], 1, "{count}");
    assert!(count["counts"].is_object(), "{count}");
    let none = search(
        &fixture.workspace,
        json!({"pattern": "no_such_symbol", "output_mode": "count"}),
        true,
    )
    .await;
    assert_eq!(none["counts"], json!({}), "{none}");
    assert_eq!(none["total_count"], 0, "{none}");
}
