# Document extraction depth parity

Source: pinned upstream `tools/read_extract.py`, `tools/file_tools.py`,
`tools/file_operations*.py`, `tools/binary_extensions.py`,
`website/docs/user-guide/features/document-extraction.md`, and
`tests/tools/test_read_extract.py`. Canonical Rust modules:
`crates/tools/src/documents.rs` and `crates/tools/src/documents/` (`pdf.rs`
with `pdf/{filters,cmap,content,layout}.rs`, `legacy_office.rs` with
`legacy_office/xls.rs`, `odf.rs`, `rtf.rs`, `epub.rs`, `pptx.rs`), wired
through `read_file.rs`, `search_files/content.rs`, `directory.rs` and
`dispatcher.rs`. This slice extended `documents.rs`, `documents/pdf.rs`,
`documents/pdf/{cmap,content,filters}.rs`, `documents/pptx.rs` and
`crates/tools/tests/document_extraction.rs`; no new files were added.

## Ported offline conversions

- PDF text layer (`documents/pdf.rs` + `documents/pdf/`): tolerant object scan
  and object streams (`/ObjStm`), Flate/raw-deflate/LZW/ASCIIHex/ASCII85/
  RunLength/Crypt-identity filters with bounded PNG (Sub/Up/Average/Paeth) and
  TIFF predictors (including packed 1/2/4-bit samples) via `DecodeParms`, page
  tree traversal, font `ToUnicode` CMaps (multi-byte codespace, `bfchar`,
  `bfrange` arrays/ranges, named `usecmap` and stream-dict `/UseCMap` base
  resolution from built-in `Identity-H`/`Identity-V` or document `/CMap` streams,
  `cidchar`/`cidrange` CID maps parsed with bounded recursion/cycle guards),
  positioned content operators (`Tj`/`TJ`/`'`/`"`/`Td`/`TD`/`Tm`/`T*/TL`), visual
  line layout with aligned multi-column Markdown table reconstruction, matching
  table headers continued across page breaks merged into one Markdown table,
  bounded form XObject recursion (resources/matrix/depth/cycle/invocation caps)
  with diagnostic counters/notices for cycle skips, depth/invocation caps and
  decode failures, image and inline-image text placeholders, encrypted-PDF
  refusal, scanned-page `EXTRACTION COVERAGE WARNING` gap map (placeholders do
  not hide coverage gaps), all-blank `NEEDS OCR` warning, bounded pages (2,000)
  and output characters (8M), and per-line redaction through `read_file`.
- PPTX/PPTM/PPSX/PPSM (`documents/pptx.rs`): numeric slide order and OOXML
  paragraph/run text, with the 1,000-slide cap surfaced as truncation metadata
  and a notice.
- ODT/ODS/ODP (`documents/odf.rs`): `content.xml` paragraphs, headings,
  tables/cells (`text:s` spacing, repeated rows/columns, covered cells, spans),
  presentation slides, note/comment skipping, and bounded table/output limits
  with truncation notices.
- RTF (`documents/rtf.rs`): groups, skipped destinations, `\'hh` with ANSI
  codepage selection (1252/1251), `\uN` fallback skip and surrogate pairs,
  paragraph/page/tab breaks, and bounded output with truncation metadata.
- EPUB (`documents/epub.rs`): `container.xml` → OPF spine → XHTML chapters,
  skipping head/style/script/title/svg, image alt placeholders, markup/entity
  fallback that strips tags before decoding entities, and bounded chapter/output
  truncation.
- Legacy binary Office (`documents/legacy_office.rs`,
  `documents/legacy_office/xls.rs`): bounded OLE compound file reader plus
  Word `.doc` piece tables with field-instruction omission, Excel `.xls` BIFF8
  `BOUNDSHEET` sheet grids (`LABEL`/`LABELSST`/`NUMBER`/`RK`/`MULRK`/`BOOLERR`/
  `FORMULA`+`STRING` cached values, hidden-sheet omission, flat-string
  fallback for minimal BIFF files), and PowerPoint `.ppt`/`.pps`/`.pot` text
  atoms.

## Package safety and parser bounds

- OOXML/ODF/EPUB ZIP reading (`documents.rs` `ZipArchive`) caps the central directory at
  4,096 entries, rejects encrypted entries and duplicate/unsafe names (absolute, drive-letter,
  traversal, NUL/backslash segments), verifies local headers match central-directory
  method/name, uses checked offset arithmetic, and enforces both the 50 MB per-part cap and a
  256 MiB package-wide decompressed budget so repeated part reads cannot inflate a zip bomb.
  The shared XML parser caps nesting depth (128) and total elements (4,000,000) before any
  recursive extractor walk. Legacy CFB reading caps directory entries and FAT sectors, and PDF
  object parsing bounds direct plus object-stream objects at 200,000.
- `documents.rs` unit tests cover encrypted-entry refusal, traversal names, entry floods,
  package decompression budgets, declared-size bombs, deep XML nesting and mismatched tags.

## Converter seam and metadata

`DocumentConverter` is the injectable seam for optional/legacy converters.
When supplied it handles upstream's anydoc extension set; without one the
built-in pure-Rust path is used. `OcrProvider` (`OcrRequest` + `ExtractionOptions`)
is the injectable OCR seam: scanned/blank PDF page numbers are handed to the
provider, successful text replaces the all-blank `NEEDS OCR` body (or is
appended as a labeled OCR section for partial gaps), and success/empty/failure
and non-offline capability are surfaced as conversion notices through
`extract_document_with_options`; the existing `extract_document` path remains
provider-free and offline. No OCR provider is bundled or wired into `read_file`
by default. `.xlsb` is converter-only and returns a clear
offline unavailable error (`optional anydoc converter ... no automatic network
conversion or install`). `read_file` extracted results include a `conversion`
object (`format`, `converter`, `offline`, PDF `pages`/`empty_pages`/`truncated`,
`tables`, `images`, and `notices` for bounded truncation, coverage gaps,
placeholders, reconstructed tables or a non-offline injected converter);
unavailable legacy errors carry the same offline metadata with
`converter: "unavailable"` and an offline notice. All extraction paths are
offline; the only place network-capable conversion can enter is an explicitly
injected `DocumentConverter`, whose `offline` flag and notice are surfaced.

## Read modes, repair and search

- Programmatic `execute_code` cell mode reaches `read_file` and
  `search_files`: read results carry gutter-free `text`, skip the model
  character budget, directory reads carry structured `entries`; content
  searches always carry ready `matches` dicts (including empty), count mode
  always carries `counts` (including empty), files searches always carry
  `files`, and model-facing loop/repeat guards do not fire.
- `search_files` content/count/files-only modes extract recognized documents
  through the same bounded offline converters before matching; extracted
  matches still pass workspace redaction. Results report
  `documents_searched` and `documents_skipped`; extraction failures become a
  bounded offline warning instead of silently disappearing.
- Missing-name Unicode-equivalent repair extracts document variants (instead
  of treating the repaired document as raw bytes), carries conversion
  unavailable metadata for binary/converter-only failures, and keeps
  similar-name suggestions.
- Rewrite hints and binary document/PDF write guards are preserved.

## Evidence

`crates/tools/tests/document_extraction.rs` builds deterministic minimal PDF
(compressed/uncompressed, positioned tables, form XObjects/images, raw
metadata, redaction), RTF, ODF, EPUB, PPTX, CFB `.doc`/`.xls`/`.ppt` (including
sheet grids and field codes), and OOXML fixtures in tempdirs and covers
conversions, coverage warnings, redaction, metadata/notices, unavailable
converters, injected converters, document search counts/skips, programmatic
read/search modes, missing-name repair and write guards. PDF module unit tests
cover filters/predictors, object-stream predictors, CMaps, layout/table
reconstruction, form/image placeholders and OCR coverage. Existing
`document_toolchain.rs`, tools library tests and module unit tests cover the
preserved notebook/DOCX/XLSX/SQLite/binary behavior.

## Bounded gaps

PDF layout/table reconstruction is a bounded heuristic over positioned text
runs; tagged PDF structure (`/StructTreeRoot`), vector graphics and charts are
not parsed, and multi-page table continuation only merges consecutive pages
whose leading table header exactly repeats the preceding page's last header
and ends on a table row (changed/repeated headers without a leading table, or
pages with intervening text, stay separate). Form XObjects recurse to a fixed
depth/invocation cap; caps now emit diagnostic counters/notices, and
image/vector content is represented by placeholders only. Named `usecmap` and
CID char/range mappings are parsed with depth/cycle caps, but glyph-level
CID-to-GID rendering and arbitrary external predefined CMap resources are not
modeled; image codecs (`DCTDecode`/`JPXDecode`/`CCITTFaxDecode`/`JBIG2Decode`)
and non-identity `Crypt` filters remain unsupported/skipped, and pages with
fewer than 20 text characters count as coverage gaps (matching the upstream
threshold). Legacy Office extraction is still best-effort text/grid output (no
styles, charts, macros or full formula evaluation), `.xlsb` remains
converter-only, and EPUB/OOXML/ODF packages have bounded part/output sizes
(PPTX slide truncation now carries a notice; DOCX/XLSX/ODF caps keep their
existing bounded-truncation behavior). OCR is an injectable seam only: no
hosted/network OCR provider is bundled or wired into `read_file`, and
conversion remains offline by default.
