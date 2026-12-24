# Document extraction depth parity

Source: pinned upstream `tools/read_extract.py`, `tools/file_tools.py`,
`tools/file_operations*.py`, `tools/binary_extensions.py`,
`website/docs/user-guide/features/document-extraction.md`, and
`tests/tools/test_read_extract.py`. Canonical Rust modules:
`crates/tools/src/documents.rs` and `crates/tools/src/documents/` (`pdf.rs`,
`legacy_office.rs`, `odf.rs`, `rtf.rs`, `epub.rs`, `pptx.rs`), wired through
`read_file.rs`, `search_files/content.rs`, `directory.rs` and `dispatcher.rs`.

## Ported offline conversions

- PDF text layer (`documents/pdf.rs`): tolerant object scan, object streams,
  Flate/ASCIIHex/ASCII85/RunLength filters, page tree traversal, `ToUnicode`
  CMaps, `Tj`/`TJ`/`'`/`"`/text-positioning operators, encrypted-PDF refusal,
  scanned-page `EXTRACTION COVERAGE WARNING` gap map, all-blank `NEEDS OCR`
  warning, bounded pages (2,000) and output characters (8M), and per-line
  redaction through `read_file`.
- PPTX/PPTM/PPSX/PPSM (`documents/pptx.rs`): numeric slide order and OOXML
  paragraph/run text.
- ODT/ODS/ODP (`documents/odf.rs`): `content.xml` paragraphs, headings,
  tables/cells (`text:s` spacing), and presentation slides.
- RTF (`documents/rtf.rs`): groups, skipped destinations, `\'hh`, `\uN`
  with fallback skip, paragraph/tab breaks, and bounded output.
- EPUB (`documents/epub.rs`): `container.xml` → OPF spine → XHTML chapters,
  skipping head/style/script, with markup-stripping fallback.
- Legacy binary Office (`documents/legacy_office.rs`): bounded OLE compound
  file reader plus Word `.doc` piece tables, Excel `.xls` BIFF8 SST/label/
  number records, and PowerPoint `.ppt`/`.pps`/`.pot` text atoms.

## Converter seam and metadata

`DocumentConverter` is the injectable seam for optional/legacy converters.
When supplied it handles upstream's anydoc extension set; without one the
built-in pure-Rust path is used. `.xlsb` is converter-only and returns a clear
offline unavailable error (`optional anydoc converter ... no automatic network
conversion or install`). `read_file` extracted results include a `conversion`
object (`format`, `converter`, `offline`, and PDF `pages`/`empty_pages`/
`truncated`); unavailable legacy errors carry the same offline metadata with
`converter: "unavailable"`.

## Read modes, repair and search

- Programmatic `execute_code` cell mode now reaches `read_file` and
  `search_files`: read results carry gutter-free `text`, skip the model
  character budget, directory reads carry structured `entries`, content
  searches always carry ready `matches` dicts (including empty), files searches
  always carry `files`, and model-facing loop/repeat guards do not fire.
- Missing-name Unicode-equivalent repair now also extracts document variants
  (instead of treating the repaired document as raw bytes); similar-name
  suggestions remain.
- Rewrite hints and binary document/PDF write guards are preserved.
- `search_files` content/count/files-only modes extract recognized documents
  through the same bounded offline converters before matching; extracted
  matches still pass workspace redaction.

## Evidence

`crates/tools/tests/document_extraction.rs` builds deterministic minimal PDF
(compressed and uncompressed), RTF, ODF, EPUB, PPTX, CFB `.doc`/`.xls`/`.ppt`,
and OOXML fixtures in tempdirs and covers conversions, coverage warnings,
redaction, metadata, unavailable converters, injected converters, document
search, programmatic read/search modes, missing-name repair and write guards.
Existing `document_toolchain.rs`, tools library tests and new module unit tests
cover the preserved notebook/DOCX/XLSX/SQLite/binary behavior.

## Bounded gaps

PDF table layout, vector/image content, some advanced CMaps/predictors and
form XObjects are not reconstructed; pages with less than 20 characters count
as coverage gaps (matching the upstream threshold), so very short pages can
receive a coverage warning. Legacy Office extraction is best-effort text (no
styles, tables or chart data), `.xlsb` remains converter-only, and no network
conversion or hosted OCR is attempted.
