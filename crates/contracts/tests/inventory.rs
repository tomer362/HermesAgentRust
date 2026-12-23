//! Validates the machine-checked upstream inventory in `PORT_SPEC/inventory/*.tsv`.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

const STATUSES: &[&str] = &["done", "partial", "gap", "none", "out_of_scope"];
const HEADER: &str = "id\tkind\tupstream_source\tstatus\tport_ref\tnotes";

#[test]
fn inventory_rows_are_well_formed() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../PORT_SPEC/inventory");
    let mut files: Vec<_> = fs::read_dir(&dir)
        .expect("PORT_SPEC/inventory exists")
        .map(|entry| entry.expect("dir entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "tsv"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no inventory TSVs found");
    let mut problems = Vec::new();
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(path).expect("read tsv");
        let mut lines = text.lines();
        if lines.next() != Some(HEADER) {
            problems.push(format!("{name}: bad header"));
            continue;
        }
        let mut seen = HashSet::new();
        let mut rows = 0;
        for (index, line) in lines.enumerate() {
            let row = index + 2;
            if line.trim().is_empty() {
                continue;
            }
            rows += 1;
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() != 6 {
                problems.push(format!(
                    "{name}:{row}: expected 6 columns, got {}",
                    cols.len()
                ));
                continue;
            }
            if cols[0].is_empty() || cols[1].is_empty() || cols[2].is_empty() {
                problems.push(format!("{name}:{row}: empty id, kind or upstream_source"));
            }
            // Code no session can use must not count as ported.
            if name == "tools.tsv"
                && matches!(cols[3], "done" | "partial")
                && !cols[5].contains("reachable from: ")
            {
                problems.push(format!(
                    "{name}:{row}: {} needs a `reachable from: ` note",
                    cols[0]
                ));
            }
            if !seen.insert(cols[0]) {
                problems.push(format!("{name}:{row}: duplicate id {}", cols[0]));
            }
            if !STATUSES.contains(&cols[3]) {
                problems.push(format!("{name}:{row}: invalid status {:?}", cols[3]));
            }
            if cols[3] == "done" && cols[4].trim().is_empty() {
                problems.push(format!(
                    "{name}:{row}: done row {} has empty port_ref",
                    cols[0]
                ));
            }
        }
        if rows == 0 {
            problems.push(format!("{name}: no rows"));
        }
    }
    assert!(
        problems.is_empty(),
        "inventory problems:\n{}",
        problems.join("\n")
    );
}
