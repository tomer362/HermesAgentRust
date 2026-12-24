//! `hermes skills opt-out|opt-in` — the `.no-bundled-skills` marker.
//!
//! Ports the marker half of `hermes_cli/skills_hub.py::{do_opt_out,do_opt_in}`. Removing pristine
//! bundled skills and re-seeding them remain gaps because the port does not track bundled installs.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

const MARKER: &str = ".no-bundled-skills";

fn marker(profile: &Path) -> PathBuf {
    profile.join(MARKER)
}

fn report_failure(path: &Path, error: &std::io::Error) {
    println!(
        "Error: Could not update opt-out marker at {}: {error}\n",
        path.display()
    );
}

/// Write the opt-out marker; existing skills stay on disk.
pub fn opt_out(profile: &Path, remove: bool) -> Result<()> {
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
    println!(
        "Note: removing pristine bundled skills is not ported; existing skills were left in place.\n"
    );
    Ok(())
}

/// Remove the opt-out marker so bundled-skill seeding may resume.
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
        if let Some(bundled) = std::env::var_os("HERMES_BUNDLED_SKILLS")
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
        {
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
            println!("Note: re-seeding bundled skills is not ported.");
        }
    }
    println!();
    Ok(())
}
