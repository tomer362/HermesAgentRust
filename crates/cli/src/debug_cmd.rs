//! `hermes debug share --local` — a redacted support report printed locally.
//!
//! Ports the local-report slice of `hermes_cli/debug.py::collect_debug_report`: the setup dump
//! plus tails of the known logs, redacted unless `--no-redact`. Uploading (paste.rs/Nous) and
//! paste deletion remain gaps.

use std::path::Path;

use anyhow::{Result, bail};

const REPORT_LOGS: [(&str, &str); 7] = [
    ("agent", "agent.log"),
    ("errors", "errors.log"),
    ("gateway", "gateway.log"),
    ("gui", "gui.log"),
    ("desktop", "desktop.log"),
    ("update", "update.log"),
    ("handoff", "desktop-update-handoff.log"),
];

fn redact_line(line: &str) -> String {
    hermes_tools::redact::file_line(line).into_owned()
}

/// Build and print the local debug report.
pub fn share_local(root: &Path, lines: usize, redact: bool) -> Result<()> {
    let mut report = crate::dump_cmd::report(root, false)?;
    report.push('\n');
    for (name, filename) in REPORT_LOGS {
        let Some(tail) = crate::logs_cmd::tail(root, name, lines)? else {
            continue;
        };
        let tail = if redact {
            tail.lines().map(redact_line).collect::<Vec<_>>().join("\n")
        } else {
            tail
        };
        report.push_str(&format!(
            "\n--- {filename} (last {lines} lines) ---\n{tail}\n"
        ));
    }
    println!("{report}");
    Ok(())
}

/// Upload paths are not ported; only `--local` is supported.
pub fn share_upload() -> Result<()> {
    bail!("debug share upload is not ported; pass --local to print the report")
}

/// Paste deletion needs the upload path, which is not ported.
pub fn delete(urls: &[String]) -> Result<()> {
    bail!(
        "debug paste deletion is not ported ({} URL(s) requested)",
        urls.len()
    )
}
