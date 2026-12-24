//! `hermes skills opt-out|opt-in` — the `.no-bundled-skills` marker plus pristine bundled-skill
//! removal and re-seed (`hermes_cli/skills_hub.py::{do_opt_out,do_opt_in}`).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

const MARKER: &str = ".no-bundled-skills";

fn marker(profile: &Path) -> PathBuf {
    profile.join(MARKER)
}

fn bundled_dir() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_BUNDLED_SKILLS") {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Some(path);
        }
    }
    let fallback = PathBuf::from("skills");
    fallback.is_dir().then_some(fallback)
}

fn confirm(prompt: &str) -> bool {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn report_failure(path: &Path, error: &std::io::Error) {
    println!(
        "Error: Could not update opt-out marker at {}: {error}\n",
        path.display()
    );
}

fn print_listed(label: &str, items: &[String]) {
    if !items.is_empty() {
        println!("{label}: {}", items.join(", "));
    }
}

/// Write the opt-out marker; with `remove`, preview and delete manifest-tracked unmodified
/// bundled skills (user-edited and hub/local skills are never touched).
pub fn opt_out(profile: &Path, remove: bool, skip_confirm: bool) -> Result<()> {
    let path = marker(profile);
    let existed = path.exists();
    if let Err(error) = fs::create_dir_all(profile).and_then(|()| {
        fs::write(
            &path,
            "This profile opted out of bundled-skill seeding (`hermes skills opt-out`).\nDelete this file to re-enable sync on the next `hermes update`.\n",
        )
    }) {
        report_failure(&path, &error);
        return Ok(());
    }
    println!(
        "{}",
        if existed {
            "Already opted out \u{2014} marker was already present."
        } else {
            "Opted out of bundled skills. Future install / update / sync runs will not seed bundled skills into this profile."
        }
    );
    println!("Marker: {}", path.display());
    if !remove {
        println!(
            "Existing skills on disk were left in place. Re-run with --remove to also delete unmodified bundled skills.\n"
        );
        return Ok(());
    }
    let Some(bundled) = bundled_dir() else {
        println!("No bundled skill source configured (set HERMES_BUNDLED_SKILLS).\n");
        return Ok(());
    };
    let preview =
        hermes_tools::skills_sync::ops::remove_pristine_bundled_skills(profile, &bundled, true);
    let candidates: Vec<String> = preview
        .get("removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if candidates.is_empty() {
        println!(
            "No pristine bundled skills to remove (nothing tracked, or all are user-modified/local).\n"
        );
        return Ok(());
    }
    println!(
        "\nWill remove {} unmodified bundled skill(s):",
        candidates.len()
    );
    println!("{}", candidates.join(", "));
    if let Some(skipped) = preview.get("skipped").and_then(Value::as_array)
        && !skipped.is_empty()
    {
        println!("Keeping {} (user-modified or non-bundled).", skipped.len());
    }
    if !skip_confirm
        && !confirm(
            "This deletes the on-disk copies. User-edited and hub/local skills are NOT touched. Continue? [y/N]: ",
        )
    {
        println!("Marker kept; no skills deleted.");
        return Ok(());
    }
    let result =
        hermes_tools::skills_sync::ops::remove_pristine_bundled_skills(profile, &bundled, false);
    println!(
        "{}",
        result
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Removed pristine bundled skills.")
    );
    let removed: Vec<String> = result
        .get("removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    print_listed("Removed", &removed);
    println!();
    Ok(())
}

/// Remove the opt-out marker so bundled-skill seeding may resume; `sync` re-seeds immediately
/// when a bundled skill source is configured.
pub fn opt_in(profile: &Path, sync: bool) -> Result<()> {
    let path = marker(profile);
    match fs::remove_file(&path) {
        Ok(()) => println!(
            "Opted back in. The next `hermes update` (or `hermes skills opt-in --sync`) will re-seed bundled skills."
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("Not opted out \u{2014} no marker to remove.");
        }
        Err(error) => {
            report_failure(&path, &error);
            return Ok(());
        }
    }
    if sync {
        if let Some(bundled) = bundled_dir() {
            match hermes_tools::skills_sync::sync_skills(profile, &bundled, false) {
                Ok(summary) => println!(
                    "Synced bundled skills: {} copied, {} updated, {} unchanged.",
                    summary.copied.len(),
                    summary.updated.len(),
                    summary.skipped
                ),
                Err(error) => println!("Error: bundled skill sync failed: {error}"),
            }
        } else {
            println!("No bundled skill source configured (set HERMES_BUNDLED_SKILLS).");
        }
    }
    println!();
    Ok(())
}
