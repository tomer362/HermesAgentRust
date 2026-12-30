//! `hermes release ...` CLI surfaces for release metadata, version stamps, artifact verification
//! and read-only git/fleet update seams. Logic lives in `release_metadata`, `release_verify`,
//! `update_git` and `update_fleet`; this module only parses/prints results.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::json;

use crate::gateway_service::SystemCommandRunner;
use crate::release_metadata::{
    InstallStampInput, derive_next_version, resolve_version_info, stamp_external_builders,
    verify_bootstrap_stamp, write_install_stamp,
};
use crate::release_verify::{
    mac_feed_references, release_channel_for_tag, require_owner_write,
    require_squirrel_downloadable, stamp_matches, verify_blockmap_size, verify_candidate_manifest,
    verify_codesign, verify_feed_entry,
};
use crate::update_fleet::{collect_fleet_rows, fleet_status_json, print_fleet_matrix};
use crate::update_git::{
    SystemGitRunner, evaluate_update_admission, git_preflight, source_repository,
};

pub fn version(root: &Path, include_untracked: bool, json_output: bool) -> Result<i32> {
    let info = resolve_version_info(&SystemGitRunner, root, include_untracked);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "base_version": info.base_version,
                "derived_version": info.derived_version,
                "display_version": info.display_version(),
                "distance": info.distance,
                "commit": info.commit,
                "branch": info.branch,
                "source": info.source,
                "dirty": info.dirty,
                "commit_date": info.commit_date,
                "distribution": info.distribution,
                "code_identity": info.code_identity(),
            }))?
        );
    } else {
        println!("Version: {}", info.display_version());
        println!("Base:    {}", info.base_version);
        println!("Source:  {}", info.source);
        if let Some(commit) = &info.commit {
            println!("Commit:  {commit}");
        }
        if let Some(branch) = &info.branch {
            println!("Branch:  {branch}");
        }
        if let Some(distance) = info.distance {
            println!("Distance:{distance}");
        }
        if info.dirty {
            println!("Dirty:   yes");
        }
        if let Some(distribution) = &info.distribution {
            println!("Dist:    {distribution}");
        }
    }
    Ok(0)
}

pub fn stamp(
    root: &Path,
    output: &Path,
    input: &InstallStampInput,
    json_output: bool,
) -> Result<i32> {
    let stamp = write_install_stamp(&SystemGitRunner, root, output, input)?;
    if json_output {
        println!("{}", serde_json::to_string_pretty(&stamp)?);
    } else {
        let commit = stamp
            .get("commit")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        let branch = stamp
            .get("branch")
            .and_then(serde_json::Value::as_str)
            .map(|branch| format!(" ({branch})"))
            .unwrap_or_default();
        let dirty = if stamp.get("dirty").and_then(serde_json::Value::as_bool) == Some(true) {
            " [DIRTY]"
        } else {
            ""
        };
        let fallback =
            if stamp.get("source").and_then(serde_json::Value::as_str) == Some("fallback") {
                " [FALLBACK]"
            } else {
                ""
            };
        println!(
            "[write_install_stamp] wrote {} -> {}{branch}{dirty}{fallback}",
            output.display(),
            &commit[..commit.len().min(12)]
        );
    }
    Ok(0)
}

pub fn verify_bootstrap(
    stamp_path: &Path,
    repo: &Path,
    expect_commit: Option<&str>,
    expect_branch: Option<&str>,
    no_source_stamp: bool,
    json_output: bool,
) -> Result<i32> {
    let errors = verify_bootstrap_stamp(
        &SystemGitRunner,
        stamp_path,
        repo,
        expect_commit,
        expect_branch,
        !no_source_stamp,
    );
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": errors.is_empty(),
                "errors": errors,
            }))?
        );
    } else if errors.is_empty() {
        println!("bootstrap version stamp verified");
    } else {
        for error in &errors {
            eprintln!("FAIL: {error}");
        }
    }
    Ok(if errors.is_empty() { 0 } else { 1 })
}

pub fn stamp_builders(tree: &Path, version: &str, json_output: bool) -> Result<i32> {
    let written = stamp_external_builders(tree, version)?;
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "version": version,
                "written": written,
            }))?
        );
    } else {
        for path in &written {
            println!("stamped {}", path.display());
        }
    }
    Ok(0)
}

pub fn next_version(published: Option<&str>, bump: &str, json_output: bool) -> Result<i32> {
    let version = derive_next_version(published, bump)?;
    if json_output {
        println!(
            "{}",
            json!({"published": published, "bump": bump, "version": version})
        );
    } else {
        println!("{version}");
    }
    Ok(0)
}

pub fn verify_blockmap(artifact: &Path, json_output: bool) -> Result<i32> {
    let chunks = verify_blockmap_size(artifact)?;
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "artifact": artifact.display().to_string(),
                "chunks": chunks,
            })
        );
    } else {
        println!("DMG blockmap verified ({} chunk(s))", chunks);
    }
    Ok(0)
}

pub fn verify_signed(
    path: &Path,
    expected_team: Option<&str>,
    strict: bool,
    json_output: bool,
) -> Result<i32> {
    let team = verify_codesign(&SystemCommandRunner, path, expected_team, strict)?;
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "path": path.display().to_string(),
                "team_id": team,
            })
        );
    } else {
        println!(
            "codesign verified: {} (TeamIdentifier={team})",
            path.display()
        );
    }
    Ok(0)
}

pub fn verify_update_zip(package: &Path, json_output: bool) -> Result<i32> {
    let size = require_squirrel_downloadable(package)?;
    let bytes = fs::read(package).with_context(|| format!("read {}", package.display()))?;
    let checked = require_owner_write(&bytes)?;
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "package": package.display().to_string(),
                "size": size,
                "entries_checked": checked,
            })
        );
    } else {
        println!(
            "Squirrel.Mac update ZIP verified: {} ({size} bytes, {checked} entry(ies) owner-writable)",
            package.display()
        );
    }
    Ok(0)
}

pub fn verify_stamp_provenance(
    stamp_path: &Path,
    tag: &str,
    commit: &str,
    channel_request_path: Option<&Path>,
    legacy_commit_build: bool,
    json_output: bool,
) -> Result<i32> {
    let stamp_text =
        fs::read_to_string(stamp_path).with_context(|| format!("read {}", stamp_path.display()))?;
    let stamp: serde_json::Value = serde_json::from_str(stamp_text.trim_start_matches('\u{feff}'))
        .context("stamp is not valid JSON")?;
    let request: Option<serde_json::Value> = match channel_request_path {
        Some(path) => {
            let text =
                fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            Some(
                serde_json::from_str(text.trim_start_matches('\u{feff}'))
                    .context("channel request is not valid JSON")?,
            )
        }
        None => None,
    };
    stamp_matches(&stamp, tag, commit, request.as_ref(), legacy_commit_build)?;
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "tag": tag,
                "commit": commit,
                "release_version": crate::release_metadata::release_version(tag),
                "channel": release_channel_for_tag(tag)?,
            })
        );
    } else {
        println!("Built package provenance matches {tag} @ {commit}");
    }
    Ok(0)
}

pub fn verify_mac_feed(feed: &Path, artifact: Option<&Path>, json_output: bool) -> Result<i32> {
    let text = fs::read_to_string(feed).with_context(|| format!("read {}", feed.display()))?;
    let references = mac_feed_references(&text)?;
    if let Some(artifact) = artifact {
        let name = feed
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("feed");
        verify_feed_entry(name, &text, artifact)?;
    }
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "feed": feed.display().to_string(),
                "references": references,
            })
        );
    } else {
        println!("macOS feed verified ({} reference(s))", references.len());
    }
    Ok(0)
}

pub fn verify_candidate(
    manifest: &Path,
    root: &Path,
    public_base: &str,
    json_output: bool,
) -> Result<i32> {
    let value = verify_candidate_manifest(root, manifest, public_base)?;
    let files = value
        .get("files")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    let packages = value
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    if json_output {
        println!(
            "{}",
            json!({
                "ok": true,
                "manifest": manifest.display().to_string(),
                "files": files,
                "packages": packages,
            })
        );
    } else {
        println!("Candidate manifest verified: {files} file receipt(s), {packages} package row(s)");
    }
    Ok(0)
}

pub fn git_status(
    repo: &Path,
    target_branch: &str,
    auto_switch_parked_branch: bool,
    home_root: Option<&Path>,
    json_output: bool,
) -> Result<i32> {
    let preflight = git_preflight(
        &SystemGitRunner,
        repo,
        target_branch,
        auto_switch_parked_branch,
        home_root,
    );
    if json_output {
        println!("{}", serde_json::to_string_pretty(&preflight)?);
    } else {
        println!("Repo:       {}", preflight.repo);
        if let Some(label) = &preflight.branch_label {
            println!("Checkout:   {label}");
        }
        if let Some(origin) = &preflight.origin_url {
            println!("Origin:     {origin}");
        }
        println!(
            "Origin kind: {}",
            if preflight.official {
                "official"
            } else if preflight.fork {
                "fork"
            } else {
                "unknown"
            }
        );
        println!("Repository: {}", preflight.repository);
        println!(
            "Upstream remote: {}",
            if preflight.upstream_remote {
                "yes"
            } else {
                "no"
            }
        );
        println!(
            "Parked branch switch: {}",
            if preflight.can_switch_parked_branch {
                "allowed".to_owned()
            } else {
                format!("refused ({})", preflight.switch_reason)
            }
        );
        for reference in &preflight.rescue_refs {
            println!("Rescue ref: {reference}");
        }
    }
    Ok(0)
}

pub fn admission(
    project_root: &Path,
    home_root: Option<&Path>,
    managed_system: Option<&str>,
    json_output: bool,
) -> Result<i32> {
    let refusal = evaluate_update_admission(project_root, home_root, managed_system);
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": refusal.is_none(),
                "refusal": refusal,
                "source_repository": source_repository(None),
            }))?
        );
    } else if let Some(refusal) = &refusal {
        println!("{}", refusal.message);
        if !refusal.update_command.is_empty() {
            println!("Update command: {}", refusal.update_command);
        }
    } else {
        println!("Install is eligible for in-place update");
    }
    Ok(if refusal.is_none() { 0 } else { 2 })
}

pub fn fleet_status(
    state_root: &Path,
    expected_sha: Option<&str>,
    pre_restart_pids: &[u32],
    json_output: bool,
) -> Result<i32> {
    if json_output {
        let pre: std::collections::BTreeSet<u32> = pre_restart_pids.iter().copied().collect();
        let payload = fleet_status_json(state_root, expected_sha, &pre);
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let pre: std::collections::BTreeSet<u32> = pre_restart_pids.iter().copied().collect();
        let rows = collect_fleet_rows(state_root, expected_sha, &pre, &Default::default());
        if rows.is_empty() {
            println!(
                "No gateway runtime state found for profile homes under {}",
                state_root.display()
            );
        } else {
            print_fleet_matrix(&rows);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release_metadata::build_install_stamp;
    use tempfile::TempDir;

    #[test]
    fn version_and_next_version_json_are_machine_readable() {
        let dir = TempDir::new().unwrap();
        assert_eq!(version(dir.path(), false, true).unwrap(), 0);
        assert_eq!(next_version(Some("0.21.5"), "patch", true).unwrap(), 0);
        assert_eq!(next_version(Some("0.21.5"), "minor", false).unwrap(), 0);
        assert!(next_version(Some("0.21.5"), "nope", false).is_err());
    }

    #[test]
    fn stamp_and_verify_bootstrap_cli_cover_round_trip() {
        let dir = TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let output = repo.join("install-stamp.json");
        let input = InstallStampInput {
            update_mechanism: "self".to_owned(),
            commit: Some("abcdef1234567890abcdef1234567890abcdef12".to_owned()),
            dirty: Some(false),
            base_version: Some("0.19.0".to_owned()),
            branch: Some("main".to_owned()),
            built_at: "2026-01-01T00:00:00+00:00".to_owned(),
            ..Default::default()
        };
        assert_eq!(stamp(&repo, &output, &input, true).unwrap(), 0);
        assert!(output.is_file());
        assert!(build_install_stamp(&SystemGitRunner, &repo, &input).is_ok());
    }

    #[test]
    fn verify_helpers_return_cleanly_for_bad_inputs() {
        let dir = TempDir::new().unwrap();
        assert!(verify_blockmap(&dir.path().join("missing.dmg"), true).is_err());
        assert!(verify_signed(&dir.path().join("missing.app"), None, true, false).is_err());
        assert!(verify_update_zip(&dir.path().join("missing.zip"), true).is_err());
        assert!(verify_mac_feed(&dir.path().join("missing.yml"), None, true).is_err());
        assert!(
            verify_candidate(
                &dir.path().join("missing.json"),
                dir.path(),
                "https://example.com",
                true,
            )
            .is_err()
        );
        assert!(git_status(&dir.path().join("missing-repo"), "main", true, None, true).is_ok());
        assert!(admission(dir.path(), None, Some("nixos"), true).is_ok());
        let state = dir.path().join("state");
        fs::create_dir_all(&state).unwrap();
        assert_eq!(fleet_status(&state, Some("abc"), &[], true).unwrap(), 0);
    }
}
