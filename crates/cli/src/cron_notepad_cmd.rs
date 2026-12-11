//! `hermes cron notepad` — read and write a job's durable key/value scratchpad.
//!
//! Ports `cron/notepad.py` through `hermes_sqlite::CronNotepad`: list/get/set/delete with the
//! upstream size caps. Prompt injection of the notepad and profile-zone timestamps remain gaps.

use std::path::Path;

use anyhow::Result;
use clap::ValueEnum;
use hermes_sqlite::{CronNotepad, NotepadError};

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum NotepadAction {
    List,
    Get,
    Set,
    Delete,
}

/// Run one notepad action, mirroring `hermes_cli/cron.py::cron_notepad` (lines 955-998).
/// Returns false when the command exits 1 (usage error, size cap, or a missing key).
pub fn run(
    root: &Path,
    job_id: &str,
    action: NotepadAction,
    key: Option<&str>,
    value: Option<&str>,
) -> Result<bool> {
    if job_id.is_empty() {
        println!("A job ID is required.");
        return Ok(false);
    }
    let notepad = CronNotepad::open(root).map_err(anyhow::Error::new)?;
    let reported = |error: NotepadError| match error {
        // Validation and cap failures are ValueError upstream: reported, exit 1.
        NotepadError::Sqlite(_) | NotepadError::Io(_) | NotepadError::Adapter(_) => {
            Err(anyhow::Error::new(error))
        }
        other => {
            println!("Notepad error: {other}");
            Ok(false)
        }
    };
    match action {
        NotepadAction::List => match notepad.list(job_id) {
            Ok(notes) => {
                if notes.is_empty() {
                    println!("Notepad for job {job_id} is empty.");
                }
                for note in notes {
                    println!(
                        "  {} = {}\n    updated: {}",
                        note.key, note.value, note.updated_at
                    );
                }
                Ok(true)
            }
            Err(error) => reported(error),
        },
        NotepadAction::Set | NotepadAction::Get | NotepadAction::Delete => {
            let usage = match action {
                NotepadAction::Set => "set <key> <value>",
                NotepadAction::Get => "get <key>",
                _ => "delete <key>",
            };
            let (Some(key), true) = (
                key,
                !matches!(action, NotepadAction::Set) || value.is_some(),
            ) else {
                println!("Usage: hermes cron notepad <job_id> {usage}");
                return Ok(false);
            };
            match action {
                NotepadAction::Set => match notepad.set(job_id, key, value.unwrap_or_default()) {
                    Ok(_) => {
                        println!("Set notepad key '{key}' for job {job_id}.");
                        Ok(true)
                    }
                    Err(error) => reported(error),
                },
                NotepadAction::Get => match notepad.get(job_id, key) {
                    Ok(Some(stored)) => {
                        println!("{stored}");
                        Ok(true)
                    }
                    Ok(None) => {
                        println!("No notepad key '{key}' for job {job_id}.");
                        Ok(false)
                    }
                    Err(error) => reported(error),
                },
                _ => match notepad.delete(job_id, key) {
                    Ok(true) => {
                        println!("Deleted notepad key '{key}' for job {job_id}.");
                        Ok(true)
                    }
                    Ok(false) => {
                        println!("No notepad key '{key}' for job {job_id}.");
                        Ok(false)
                    }
                    Err(error) => reported(error),
                },
            }
        }
    }
}
