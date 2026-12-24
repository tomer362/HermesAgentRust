#![forbid(unsafe_code)]

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use hermes_tools::documents::extract_document_bytes;
use hermes_tools::workspace::Workspace;
use hermes_tools::{patch, read_file, search_files, write_file};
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

async fn read_at(workspace: &Arc<Workspace>, path: &str, offset: i64, limit: i64) -> Value {
    let raw = read_file::invoke(
        Arc::clone(workspace),
        &json!({"path": path, "offset": offset, "limit": limit}),
    )
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn write(workspace: &Arc<Workspace>, path: &str, content: &str) -> Value {
    let raw = write_file::invoke(
        Arc::clone(workspace),
        &json!({"path": path, "content": content}),
    )
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn search(workspace: &Arc<Workspace>, arguments: Value) -> Value {
    let raw = search_files::invoke(Arc::clone(workspace), &arguments)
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

#[tokio::test]
async fn reads_notebooks_docx_xlsx_and_sqlite_documents() {
    let fixture = fixture();
    let notebook = serde_json::json!({
        "cells": [
            {"cell_type": "markdown", "source": "# Heading"},
            {"cell_type": "code", "source": "print(1)",
             "outputs": [{"output_type": "stream", "text": "one\n"}]}
        ]
    });
    std::fs::write(fixture.project.join("demo.ipynb"), notebook.to_string()).unwrap();
    let result = read(&fixture.workspace, "demo.ipynb").await;
    assert_eq!(result["extracted_document"], true);
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("# ── Markdown cell 1 ──"), "{content}");
    assert!(content.contains("print(1)"), "{content}");

    let docx = stored_zip(&[(
        "word/document.xml",
        br#"<w:document xmlns:w="x"><w:body><w:p><w:r><w:t>Report body</w:t></w:r></w:p></w:body></w:document>"#,
    )]);
    std::fs::write(fixture.project.join("report.docx"), docx).unwrap();
    let result = read(&fixture.workspace, "report.docx").await;
    assert_eq!(result["extracted_document"], true);
    assert!(result["content"].as_str().unwrap().contains("Report body"));

    let workbook = br#"<workbook xmlns="s" xmlns:r="r"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let rels = br#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
    let sheet = br#"<worksheet xmlns="s"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Name</t></is></c><c r="B1"><v>95</v></c></row></sheetData></worksheet>"#;
    let xlsx = stored_zip(&[
        ("xl/workbook.xml", workbook),
        ("xl/_rels/workbook.xml.rels", rels),
        ("xl/worksheets/sheet1.xml", sheet),
    ]);
    std::fs::write(fixture.project.join("sheet.xlsx"), xlsx).unwrap();
    let result = read(&fixture.workspace, "sheet.xlsx").await;
    assert_eq!(result["extracted_document"], true);
    assert!(result["content"].as_str().unwrap().contains("Name\t95"));

    let database_path = fixture.project.join("state.db");
    {
        let connection = rusqlite::Connection::open(&database_path).unwrap();
        connection
            .execute("CREATE TABLE t (name TEXT)", [])
            .unwrap();
        connection
            .execute("INSERT INTO t VALUES ('alpha')", [])
            .unwrap();
    }
    let result = read(&fixture.workspace, "state.db").await;
    assert_eq!(result["extracted_document"], true);
    let content = result["content"].as_str().unwrap();
    assert!(content.contains("## t  (1 rows)"), "{content}");
    assert!(content.contains("| alpha |"), "{content}");

    std::fs::write(fixture.project.join("broken.docx"), b"not a zip").unwrap();
    let result = read(&fixture.workspace, "broken.docx").await;
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("document extraction failed"), "{error}");
    assert!(error.contains(".docx"), "{error}");
}

#[test]
fn extract_document_bytes_refuses_unsupported_types_and_bad_sqlite() {
    let error = extract_document_bytes(b"data", "file.xyz").unwrap_err();
    assert!(error.to_string().contains("Unsupported document type"));
    let error = extract_document_bytes(b"data", "file.pdf").unwrap_err();
    assert!(error.to_string().contains("Not a valid PDF"));
    let error = extract_document_bytes(b"not sqlite", "state.db").unwrap_err();
    assert!(error.to_string().contains("magic bytes"));
}

#[tokio::test]
async fn redacts_file_read_content_and_secret_bearing_files() {
    let fixture = fixture();
    let token = "ghp_Ab1cAb1cAb1cAb1cAb1c";
    std::fs::write(
        fixture.project.join("notes.txt"),
        format!("token {token}\npassword --password hunter2hunter2\n"),
    )
    .unwrap();
    let result = read(&fixture.workspace, "notes.txt").await;
    let content = result["content"].as_str().unwrap();
    assert!(!content.contains(token), "{content}");
    assert!(content.contains("«redacted:ghp_…»"), "{content}");
    assert!(!content.contains("hunter2hunter2"), "{content}");

    let opaque = "3JcQ1UqZ8mNp4Rt6vWx2Yb9Ad0Ef7Gh5Ij2kS";
    std::fs::write(
        fixture.project.join(".bashrc"),
        format!("export ADS_API_TOKEN={opaque}\nMAX_TOKENS=100\n"),
    )
    .unwrap();
    let result = read(&fixture.workspace, ".bashrc").await;
    let content = result["content"].as_str().unwrap();
    assert!(!content.contains(opaque), "{content}");
    assert!(content.contains("«redacted-secret»"), "{content}");
    assert!(content.contains("MAX_TOKENS=100"), "{content}");

    let project_config = fixture.project.join("config.yaml");
    std::fs::write(&project_config, format!("ADS_API_TOKEN: {opaque}\n")).unwrap();
    let result = read(&fixture.workspace, "config.yaml").await;
    assert!(
        result["content"].as_str().unwrap().contains(opaque),
        "a project config is source, not a secret-bearing file"
    );
    assert!(hermes_tools::redact::is_secret_file_path(
        "/home/user/.hermes/config.yaml"
    ));
    assert!(!hermes_tools::redact::is_secret_file_path(
        "/project/config.yaml"
    ));
}

#[tokio::test]
async fn read_dedup_uses_settled_tail_keys_and_survives_generation_reset() {
    let fixture = fixture();
    std::fs::write(fixture.project.join("log.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    let first = read_at(&fixture.workspace, "log.txt", -2, 2).await;
    assert_eq!(first["content"], "3|three\n4|four");
    let stub = read_at(&fixture.workspace, "log.txt", 3, 2).await;
    assert_eq!(stub["dedup"], true);
    let blocked = read_at(&fixture.workspace, "log.txt", 3, 2).await;
    assert!(blocked["error"].as_str().unwrap().contains("BLOCKED"));

    fixture.workspace.reset_read_generation();
    let recovered = read_at(&fixture.workspace, "log.txt", 3, 2).await;
    assert_eq!(recovered["content"], "3|three\n4|four");
    assert!(recovered.get("dedup").is_none());
    let stub = read_at(&fixture.workspace, "log.txt", 3, 2).await;
    assert_eq!(stub["dedup"], true);
}

#[tokio::test]
async fn not_found_cache_is_defeated_by_creation_and_writes() {
    let fixture = fixture();
    let missing = read(&fixture.workspace, "later.txt").await;
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("File not found")
    );
    assert_eq!(missing["not_found"], true);
    let again = read(&fixture.workspace, "later.txt").await;
    assert!(again["error"].as_str().unwrap().contains("File not found"));

    std::fs::write(fixture.project.join("later.txt"), "out-of-band\n").unwrap();
    let created = read(&fixture.workspace, "later.txt").await;
    assert_eq!(created["content"], "1|out-of-band");

    let absent = read(&fixture.workspace, "written.txt").await;
    assert_eq!(absent["not_found"], true);
    let written = write(&fixture.workspace, "written.txt", "from tool\n").await;
    assert_eq!(written["verified"], true);
    let after = read(&fixture.workspace, "written.txt").await;
    assert_eq!(after["content"], "1|from tool");
}

#[tokio::test]
async fn blind_patches_receive_the_blind_patch_refusal() {
    let fixture = fixture();
    std::fs::write(fixture.project.join("file.txt"), "one\ntwo\n").unwrap();
    let patched = patch::invoke(
        Arc::clone(&fixture.workspace),
        &json!({"path": "file.txt", "old_string": "one", "new_string": "ONE"}),
    )
    .await
    .unwrap();
    let patched: Value = serde_json::from_str(&patched).unwrap();
    assert_eq!(patched["success"], true);
    let refused = write(&fixture.workspace, "file.txt", "replace\n").await;
    assert_eq!(refused["stale_write_blocked"], true);
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("Your patch changed this file"), "{error}");
    assert!(error.contains("was NOT modified"), "{error}");
}

#[tokio::test]
async fn read_guards_disclose_binary_type_and_transcode_utf16() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("picture.txt"),
        [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; 4100]].concat(),
    )
    .unwrap();
    let result = read(&fixture.workspace, "picture.txt").await;
    let error = result["error"].as_str().unwrap();
    assert!(error.contains("PNG image data"), "{error}");
    assert!(error.contains("KB"), "{error}");
    assert_eq!(result["is_binary"], true);

    std::fs::write(fixture.project.join("image.png"), "not really").unwrap();
    let result = read(&fixture.workspace, "image.png").await;
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Cannot read binary file")
    );

    let mut encoded = vec![0xff, 0xfe];
    for unit in "hello\nworld\n".encode_utf16() {
        encoded.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(fixture.project.join("utf16.txt"), encoded).unwrap();
    let result = read(&fixture.workspace, "utf16.txt").await;
    assert_eq!(result["content"], "1|hello\n2|world");
    assert!(
        result["hint"]
            .as_str()
            .unwrap()
            .contains("Transcoded from UTF-16-LE")
    );
}

#[tokio::test]
async fn missing_names_are_repaired_or_suggested() {
    let fixture = fixture();
    std::fs::write(fixture.project.join("caf\u{00e9}.txt"), "nfc\n").unwrap();
    let variant = fixture
        .workspace
        .unicode_variant(Path::new("cafe\u{0301}.txt"))
        .unwrap();
    assert!(variant.is_some(), "expected a unique unicode variant match");
    let result = read(&fixture.workspace, "cafe\u{0301}.txt").await;
    assert_eq!(result["content"], "1|nfc");
    if let Some(hint) = result["hint"].as_str() {
        assert!(hint.contains("unicode-equivalent"), "{hint}");
    } else {
        #[cfg(not(target_os = "macos"))]
        panic!("a byte-different spelling should add a repair note: {result}");
        #[cfg(target_os = "macos")]
        let _ = result;
    }

    std::fs::write(fixture.project.join("AGENTS.md"), "rules\n").unwrap();
    let missing = read(&fixture.workspace, "AGENT.md").await;
    let similar = missing["similar_files"].as_array().unwrap();
    assert!(
        similar
            .iter()
            .any(|path| path.as_str().unwrap().ends_with("AGENTS.md")),
        "{similar:?}"
    );
}

#[tokio::test]
async fn write_guards_cover_binary_documents_sidecars_and_new_pdf() {
    let fixture = fixture();
    for name in ["new.docx", "macro.docm", "legacy.epub"] {
        let result = write(&fixture.workspace, name, "text").await;
        let error = result["error"].as_str().unwrap();
        assert!(error.contains("binary document"), "{name}: {error}");
        assert!(!fixture.project.join(name).exists());
    }
    let pdf = write(&fixture.workspace, "generated.pdf", "%PDF-1.4\n%%EOF\n").await;
    assert!(pdf.get("error").is_none(), "{pdf}");
    std::fs::write(fixture.project.join("existing.pdf"), b"%PDF-1.4\n").unwrap();
    let refused = write(&fixture.workspace, "existing.pdf", "text").await;
    assert!(
        refused["error"].as_str().unwrap().contains("existing PDF"),
        "{refused}"
    );
    let sidecar = write(&fixture.workspace, "state.db-wal", "garbage").await;
    assert!(
        sidecar["error"]
            .as_str()
            .unwrap()
            .contains("SQLite sidecar"),
        "{sidecar}"
    );
    let existing_png = fixture.project.join("icon.png");
    std::fs::write(&existing_png, b"\x89PNG\r\n\x1a\n").unwrap();
    let refused = write(&fixture.workspace, "icon.png", "text").await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("existing binary file"),
        "{refused}"
    );
    assert_eq!(std::fs::read(&existing_png).unwrap(), b"\x89PNG\r\n\x1a\n");
}

#[tokio::test]
async fn rewrite_hint_flags_large_near_identical_overwrites() {
    let fixture = fixture();
    let old = (0..800)
        .map(|index| format!("line {index}: {}\n", "x".repeat(40)))
        .collect::<String>();
    std::fs::write(fixture.project.join("mod.py"), &old).unwrap();
    let _ = read(&fixture.workspace, "mod.py").await;
    let new = old
        .replace("line 400:", "line 400 (edited):")
        .replace("line 401:", "line 401 (edited):");
    let result = write(&fixture.workspace, "mod.py", &new).await;
    assert!(result.get("error").is_none(), "{result}");
    assert!(result["hint"].as_str().unwrap().contains("patch"));
    assert_eq!(
        std::fs::read_to_string(fixture.project.join("mod.py")).unwrap(),
        new
    );
    let small = write(&fixture.workspace, "small.py", "a\n").await;
    assert!(small.get("hint").is_none());
}

#[tokio::test]
async fn search_supports_multiline_patterns_zero_match_hints_and_completeness() {
    let fixture = fixture();
    std::fs::write(
        fixture.project.join("mod.py"),
        "def setup():\n    init_db()\n    return True\n\nTOKEN_ALPHA = 1\n",
    )
    .unwrap();
    let multiline = search(
        &fixture.workspace,
        json!({"pattern": r"def setup\(\):\n    init_db\(\)"}),
    )
    .await;
    assert_eq!(multiline["total_count"], 1);
    assert!(multiline["warning"].as_str().unwrap().contains("multiline"));

    let case = search(&fixture.workspace, json!({"pattern": "token_alpha"})).await;
    assert_eq!(case["total_count"], 0);
    let warning = case["warning"].as_str().unwrap();
    assert!(warning.contains("case-insensitive"), "{warning}");
    assert!(warning.contains("mod.py"), "{warning}");

    let complete = search(
        &fixture.workspace,
        json!({"pattern": "TOKEN_ALPHA", "output_mode": "count"}),
    )
    .await;
    assert!(
        complete["complete"]
            .as_str()
            .unwrap()
            .starts_with("Complete: 1 matching lines in 1 files")
    );
    assert!(
        complete["complete"]
            .as_str()
            .unwrap()
            .contains("none match")
    );

    std::fs::write(fixture.project.join(".hidden.py"), "HIDDEN_TOKEN = 1\n").unwrap();
    let hidden = search(&fixture.workspace, json!({"pattern": "HIDDEN_TOKEN"})).await;
    assert_eq!(hidden["total_count"], 0);
    assert!(
        hidden["warning"]
            .as_str()
            .unwrap()
            .contains("hidden or gitignored")
    );
    assert!(hidden["warning"].as_str().unwrap().contains(".hidden.py"));
}

#[tokio::test]
async fn repeated_searches_warn_then_block_and_other_tools_reset() {
    let fixture = fixture();
    std::fs::write(fixture.project.join("a.txt"), "needle\n").unwrap();
    let arguments = json!({"pattern": "needle", "target": "files"});
    for _ in 0..2 {
        let result = search(&fixture.workspace, arguments.clone()).await;
        assert!(result.get("_warning").is_none());
        assert!(result.get("error").is_none());
    }
    let warning = search(&fixture.workspace, arguments.clone()).await;
    assert!(
        warning["_warning"]
            .as_str()
            .unwrap()
            .contains("this exact search 3 times consecutively"),
        "{warning}"
    );
    let blocked = search(&fixture.workspace, arguments.clone()).await;
    assert!(blocked["error"].as_str().unwrap().contains("BLOCKED"));
    fixture.workspace.reset_read_hits();
    let fresh = search(&fixture.workspace, arguments).await;
    assert!(fresh.get("error").is_none());
    assert!(fresh.get("_warning").is_none());
}

#[tokio::test]
async fn modified_file_order_returns_newest_first() {
    let fixture = fixture();
    for (name, age) in [("old.rs", 300u64), ("mid.rs", 200), ("new.rs", 100)] {
        let path = fixture.project.join(name);
        std::fs::write(&path, "").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        let time = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        file.set_modified(time).unwrap();
    }
    let result = search(
        &fixture.workspace,
        json!({"pattern": "*.rs", "target": "files", "order": "modified"}),
    )
    .await;
    let files: Vec<String> = result["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| relative_path(value.as_str().unwrap()))
        .collect();
    assert_eq!(files, ["new.rs", "mid.rs", "old.rs"]);
}

/// Normalize a workspace-relative search result path across Unix (`./a/b`) and
/// Windows (`.\a\b`) separators.
fn relative_path(value: &str) -> String {
    Path::new(value)
        .components()
        .filter_map(|component| match component {
            Component::CurDir => None,
            other => Some(other.as_os_str().to_string_lossy().into_owned()),
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(unix)]
#[tokio::test]
async fn fifo_reads_return_a_note_without_opening_the_entry() {
    let fixture = fixture();
    let fifo = fixture.project.join("live.pipe");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    if !status.success() {
        return;
    }
    let result = read(&fixture.workspace, "live.pipe").await;
    assert_eq!(result["success"], false);
    assert!(result["note"].as_str().unwrap().contains("FIFO"));
}

#[tokio::test]
async fn nt_namespace_paths_are_rejected_raw() {
    let fixture = fixture();
    for tool in ["read_file", "search_files"] {
        let raw = if tool == "read_file" {
            read_file::invoke(
                Arc::clone(&fixture.workspace),
                &json!({"path": "\\??\\C:\\secret.txt"}),
            )
            .await
        } else {
            search_files::invoke(
                Arc::clone(&fixture.workspace),
                &json!({"pattern": "x", "path": "\\??\\C:\\secret"}),
            )
            .await
        };
        assert!(raw.is_err(), "{tool} accepted an NT namespace path");
    }
    let write = write_file::invoke(
        Arc::clone(&fixture.workspace),
        &json!({"path": "\\??\\C:\\secret.txt", "content": "x"}),
    )
    .await
    .unwrap();
    let write: Value = serde_json::from_str(&write).unwrap();
    assert!(
        write["error"].as_str().unwrap().contains("denied"),
        "{write}"
    );
}
