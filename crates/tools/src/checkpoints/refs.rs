//! The one reading of a `/rollback` argument every surface shares: a 1-based list number or a
//! checkpoint hash (`agent/checkpoints/refs.py`).
//!
//! A hash copied from the `/rollback` list keeps naming the same checkpoint after another is
//! taken (a list position moves), and a short hash can be all digits. A digit string without a
//! leading zero is a list number while it is in range (`1..N`); any other string of 4+
//! characters (the hash minimum) is a hash. Shorter out-of-range digits stay the list-number
//! error.

use super::manager::CheckpointEntry;

const MIN_HASH: usize = 4;

/// Resolve `reference` against checkpoints listed newest first.
pub fn resolve_checkpoint_ref(
    checkpoints: &[CheckpointEntry],
    reference: &str,
) -> Result<String, String> {
    let reference = reference.trim();
    if !reference.is_empty() && reference.chars().all(|ch| ch.is_ascii_digit()) {
        if !reference.starts_with('0')
            && let Ok(number) = reference.parse::<usize>()
            && number >= 1
            && number <= checkpoints.len()
        {
            return Ok(checkpoints[number - 1].hash.clone());
        }
        if reference.len() < MIN_HASH {
            return Err(format!(
                "Invalid checkpoint number. Use 1-{}.",
                checkpoints.len()
            ));
        }
    }
    Ok(reference.to_owned())
}
