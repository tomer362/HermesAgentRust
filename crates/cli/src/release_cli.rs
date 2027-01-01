//! CLI printing/dispatch helpers for release candidate, docs and installer metadata actions.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::installer_helpers::install_manifest_json;
use crate::release_candidate::{
    assemble_candidate_manifest, plan_receipt_transitions, plan_transitions, validate_candidates,
    verify_sha256sums, write_appinstaller, write_sha256sums,
};
use crate::release_docs::{
    DEFAULT_REPO, check_doc_links_with_mirror, render_channel_page_from_manifest, write_llms_files,
};

fn read_json(path: &Path) -> Result<Value> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("parse {}", path.display()))
}

fn fail(message: impl std::fmt::Display, json_output: bool) -> Result<i32> {
    if json_output {
        println!("{}", json!({"ok": false, "error": message.to_string()}));
    } else {
        eprintln!("error: {message}");
    }
    Ok(1)
}

#[allow(clippy::too_many_arguments)]
pub fn validate_candidate(
    manifest_path: &Path,
    tag: &str,
    commit: &str,
    public_base: &str,
    archive: &str,
    release_epoch: Option<u64>,
    json_output: bool,
) -> Result<i32> {
    let manifest = match read_json(manifest_path) {
        Ok(value) => value,
        Err(error) => return fail(error, json_output),
    };
    match validate_candidates(&manifest, tag, commit, public_base, release_epoch, archive) {
        Ok(rows) => {
            if json_output {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "tag": tag,
                        "commit": commit,
                        "archive": archive,
                        "targets": rows.keys().collect::<Vec<_>>(),
                    })
                );
            } else {
                println!(
                    "Candidate manifest verified: {} package target(s)",
                    rows.len()
                );
            }
            Ok(0)
        }
        Err(error) => fail(error, json_output),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn assemble_candidate(
    root: &Path,
    tag: &str,
    commit: &str,
    public_base: &str,
    archive: &str,
    release_epoch: u64,
    smoke_results_path: &Path,
    output: &Path,
    json_output: bool,
) -> Result<i32> {
    let smoke_results = match read_json(smoke_results_path) {
        Ok(value) => value,
        Err(error) => return fail(error, json_output),
    };
    let manifest = match assemble_candidate_manifest(
        root,
        tag,
        commit,
        public_base,
        archive,
        release_epoch,
        smoke_results,
    ) {
        Ok(manifest) => manifest,
        Err(error) => return fail(error, json_output),
    };
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    fs::write(output, text)?;
    let packages = manifest["packages"].as_array().map_or(0, Vec::len);
    let files = manifest["files"].as_array().map_or(0, Vec::len);
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "manifest": output.display().to_string(),
                "manifest_sha256": crate::release_candidate::manifest_digest(&manifest)?,
                "packages": packages,
                "files": files,
            })
        );
    } else {
        println!(
            "Candidate manifest assembled: {} ({packages} package row(s), {files} file receipt(s))",
            output.display()
        );
    }
    Ok(0)
}

pub fn transition_plan(
    previous_path: &Path,
    candidate_path: &Path,
    receipt: Option<&str>,
    public_base: &str,
    json_output: bool,
) -> Result<i32> {
    let previous = read_json(previous_path)?;
    let candidate = read_json(candidate_path)?;
    let transitions = match receipt {
        Some(receipt) => plan_receipt_transitions(&previous, &candidate, receipt, public_base),
        None => plan_transitions(&previous, &candidate, public_base),
    };
    let transitions = match transitions {
        Ok(transitions) => transitions,
        Err(error) => return fail(error, json_output),
    };
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Array(transitions))?
        );
    } else if transitions.is_empty() {
        println!("No shared desktop targets to transition");
    } else {
        for row in &transitions {
            let target = row["target"].as_str().unwrap_or("");
            let old = row["transition"]["old"]["version"].as_str().unwrap_or("");
            let new = row["transition"]["new"]["version"].as_str().unwrap_or("");
            println!("{target}: {old} -> {new}");
        }
    }
    Ok(0)
}

pub fn write_checksums(
    manifest_path: &Path,
    root: &Path,
    output: &Path,
    json_output: bool,
) -> Result<i32> {
    let manifest = match read_json(manifest_path) {
        Ok(value) => value,
        Err(error) => return fail(error, json_output),
    };
    match write_sha256sums(root, &manifest, output) {
        Ok(sums) => {
            let count = sums.lines().filter(|line| !line.trim().is_empty()).count();
            if json_output {
                println!(
                    "{}",
                    json!({"ok": true, "checksums": output.display().to_string(), "files": count})
                );
            } else {
                println!("Wrote {count} checksum line(s) to {}", output.display());
            }
            Ok(0)
        }
        Err(error) => fail(error, json_output),
    }
}

pub fn verify_checksums(root: &Path, checksums: &Path, json_output: bool) -> Result<i32> {
    let text = match fs::read_to_string(checksums) {
        Ok(text) => text,
        Err(error) => return fail(error, json_output),
    };
    match verify_sha256sums(root, &text) {
        Ok(count) => {
            if json_output {
                println!("{}", json!({"ok": true, "files": count}));
            } else {
                println!("Verified {count} file(s) from {}", checksums.display());
            }
            Ok(0)
        }
        Err(error) => fail(error, json_output),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn appinstaller(
    output: &Path,
    identity: &str,
    publisher: &str,
    version: &str,
    self_uri: &str,
    artifact_uri: &str,
    update_policy: &str,
    json_output: bool,
) -> Result<i32> {
    match write_appinstaller(
        output,
        identity,
        publisher,
        version,
        self_uri,
        artifact_uri,
        update_policy,
    ) {
        Ok(()) => {
            if json_output {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "output": output.display().to_string(),
                        "version": version,
                        "update_policy": update_policy,
                    })
                );
            } else {
                println!("Wrote App Installer descriptor to {}", output.display());
            }
            Ok(0)
        }
        Err(error) => fail(error, json_output),
    }
}

pub fn docs_index(
    docs_dir: &Path,
    output_dir: &Path,
    site_base: &str,
    source_prefix: &str,
    json_output: bool,
) -> Result<i32> {
    if !docs_dir.is_dir() {
        return fail(
            format!("docs directory not found: {}", docs_dir.display()),
            json_output,
        );
    }
    let (index_bytes, full_bytes) =
        write_llms_files(docs_dir, output_dir, site_base, source_prefix)?;
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "docs_dir": docs_dir.display().to_string(),
                "output_dir": output_dir.display().to_string(),
                "index_bytes": index_bytes,
                "full_bytes": full_bytes,
            })
        );
    } else {
        println!(
            "Wrote {} ({index_bytes} bytes)",
            output_dir.join("llms.txt").display()
        );
        println!(
            "Wrote {} ({full_bytes} bytes)",
            output_dir.join("llms-full.txt").display()
        );
    }
    Ok(0)
}

pub fn docs_links_with_options(
    docs_dir: &Path,
    mirror: Option<&Path>,
    en_only: bool,
    fix: bool,
    include_generated: bool,
    json_output: bool,
) -> Result<i32> {
    if !docs_dir.is_dir() {
        return fail(
            format!("docs directory not found: {}", docs_dir.display()),
            json_output,
        );
    }
    let mirror_path = if en_only {
        None
    } else if let Some(mirror) = mirror {
        if !mirror.is_dir() {
            return fail(
                format!("mirror directory not found: {}", mirror.display()),
                json_output,
            );
        }
        Some(mirror.to_path_buf())
    } else {
        crate::release_docs::default_zh_mirror(docs_dir)
    };
    let report =
        check_doc_links_with_mirror(docs_dir, mirror_path.as_deref(), fix, include_generated)?;
    let code = if !report.unresolved.is_empty() {
        1
    } else if fix {
        0
    } else if !report.route_style.is_empty() {
        1
    } else {
        0
    };
    if json_output {
        println!(
            "{}",
            json!({
                "ok": code == 0,
                "route_style": report.route_style,
                "unresolved": report.unresolved,
                "rewritten_files": report.rewritten_files,
            })
        );
    } else if !report.unresolved.is_empty() {
        eprintln!("Route-style links that match no doc file (fix the target first):");
        for line in &report.unresolved {
            eprintln!("  {line}");
        }
    } else if fix {
        println!(
            "Rewrote {} route-style links in {} files.",
            report.route_style.len(),
            report.rewritten_files
        );
    } else if !report.route_style.is_empty() {
        eprintln!(
            "Route-style links found in hand-authored docs. They 404 on GitHub; write a relative\nMarkdown path instead (`../user-guide/profiles.md#anchor`) or run\n`hermes release docs-links --fix`:"
        );
        for line in &report.route_style {
            eprintln!("  {line}");
        }
    } else {
        println!("OK: no route-style links in hand-authored docs.");
    }
    Ok(code)
}

pub fn downloads_page(
    manifest_path: &Path,
    base_url: &str,
    output: Option<&Path>,
    repo: &str,
    proofs_path: Option<&Path>,
    json_output: bool,
) -> Result<i32> {
    let manifest = match read_json(manifest_path) {
        Ok(value) => value,
        Err(error) => return fail(error, json_output),
    };
    let proofs = match proofs_path {
        Some(path) => match read_json(path) {
            Ok(value) => Some(value),
            Err(error) => return fail(error, json_output),
        },
        None => crate::release_docs::bundled_windows_vm_proofs(),
    };
    let repo = if repo.is_empty() { DEFAULT_REPO } else { repo };
    match render_channel_page_from_manifest(&manifest, base_url, repo, proofs.as_ref()) {
        Ok(html) => {
            if let Some(output) = output {
                if let Some(parent) = output
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(output, html.as_bytes())?;
            } else if !json_output {
                print!("{html}");
            }
            if json_output {
                println!(
                    "{}",
                    json!({
                        "ok": true,
                        "output": output.map(|path| path.display().to_string()),
                        "bytes": html.len(),
                        "tag": manifest.get("tag"),
                        "archive": manifest.get("archive"),
                    })
                );
            } else if let Some(output) = output {
                println!("Wrote downloads page to {}", output.display());
            }
            Ok(0)
        }
        Err(error) => fail(error, json_output),
    }
}

pub fn installer_manifest(include_desktop: bool, json_output: bool) -> Result<i32> {
    if json_output {
        println!("{}", install_manifest_json(include_desktop));
    } else {
        // The install.sh protocol always emits compact JSON; human mode prints the same
        // machine manifest plus a readable stage list.
        println!("{}", install_manifest_json(include_desktop));
    }
    Ok(0)
}
