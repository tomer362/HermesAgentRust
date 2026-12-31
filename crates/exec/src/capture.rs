//! Output capture shared by every backend: the bounded head/tail collector of foreground
//! runs, incremental UTF-8 decoding, and ANSI stripping.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hermes_config::vault::ExactValueStreamScrubber;

const HEAD_BYTES: usize = 80_000;
const TAIL_BYTES: usize = 120_000;
/// Hard ceiling on a foreground spill file (upstream `_SPILL_CAP_CHARS`).
pub const SPILL_CAP_CHARS: usize = 5_000_000;
/// Spill files older than this are pruned opportunistically (`_SPILL_MAX_AGE_S`).
pub const SPILL_MAX_AGE_SECONDS: u64 = 7 * 86400;

struct Spill {
    path: PathBuf,
    file: Option<File>,
    chars: usize,
    capped: bool,
    failed: bool,
}

impl Spill {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            chars: 0,
            capped: false,
            failed: false,
        }
    }

    fn ensure_open(&mut self, backlog: &[u8]) -> bool {
        if self.file.is_some() {
            return true;
        }
        if self.failed {
            return false;
        }
        let Some(parent) = self.path.parent() else {
            self.failed = true;
            return false;
        };
        if let Err(error) = fs::create_dir_all(parent) {
            let _ = error;
            self.failed = true;
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path)
        {
            Ok(mut file) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                }
                let text = String::from_utf8_lossy(backlog);
                if let Err(error) = file.write_all(text.as_bytes()) {
                    let _ = error;
                    self.failed = true;
                    return false;
                }
                self.chars = text.chars().count();
                self.file = Some(file);
                true
            }
            Err(_) => {
                self.failed = true;
                false
            }
        }
    }

    fn write(&mut self, text: &str) {
        if self.capped || self.failed {
            return;
        }
        let Some(file) = self.file.as_mut() else {
            return;
        };
        let count = text.chars().count();
        let budget = SPILL_CAP_CHARS.saturating_sub(self.chars);
        if budget == 0 || count > budget {
            let slice: String = text.chars().take(budget).collect();
            let _ = file.write_all(slice.as_bytes());
            let _ = file.write_all(b"\n... [spill capped at 5,000,000 chars] ...\n");
            self.capped = true;
        } else {
            if file.write_all(text.as_bytes()).is_err() {
                self.failed = true;
                return;
            }
            self.chars += count;
        }
    }

    fn close(&mut self) -> Option<PathBuf> {
        let file = self.file.take()?;
        let _ = file.sync_all();
        Some(self.path.clone())
    }
}

/// Keeps the first `HEAD_BYTES` and last `TAIL_BYTES` of a stream; when a spill path is set,
/// the full stream is teed there on first overflow (up to `SPILL_CAP_CHARS`).
#[derive(Default)]
pub struct Collector {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
    chars: usize,
    spill: Option<Spill>,
    scrubber: ExactValueStreamScrubber,
}

impl Collector {
    pub fn with_spill(path: Option<PathBuf>) -> Self {
        Self {
            spill: path.map(Spill::new),
            ..Self::default()
        }
    }

    /// Collector with an explicit exact-value stream scrubber bound to a profile scope.
    pub fn with_scrubber(path: Option<PathBuf>, scrubber: ExactValueStreamScrubber) -> Self {
        Self {
            spill: path.map(Spill::new),
            scrubber,
            ..Self::default()
        }
    }

    /// Scrub registered exact values on the way in, before any head/tail cut can split one.
    pub fn push(&mut self, chunk: &[u8]) {
        if self.scrubber.has_values() || self.scrubber.held_back_len() > 0 {
            let text = String::from_utf8_lossy(chunk);
            let scrubbed = self.scrubber.feed(&text);
            if !scrubbed.is_empty() {
                self.push_raw(scrubbed.as_bytes());
            }
            return;
        }
        self.push_raw(chunk);
    }

    fn push_raw(&mut self, chunk: &[u8]) {
        if let Some(spill) = self.spill.as_mut()
            && !spill.capped
            && !spill.failed
        {
            if spill.file.is_none() && self.total + chunk.len() > HEAD_BYTES + TAIL_BYTES {
                let mut backlog = Vec::with_capacity(self.head.len() + self.tail.len());
                backlog.extend_from_slice(&self.head);
                backlog.extend_from_slice(&self.tail);
                if spill.ensure_open(&backlog) {
                    let new_text = String::from_utf8_lossy(chunk).into_owned();
                    spill.write(&new_text);
                }
            } else if spill.file.is_some() {
                let new_text = String::from_utf8_lossy(chunk).into_owned();
                spill.write(&new_text);
            }
        }
        self.total += chunk.len();
        self.chars += String::from_utf8_lossy(chunk).chars().count();
        let room = HEAD_BYTES.saturating_sub(self.head.len());
        let (head, rest) = chunk.split_at(room.min(chunk.len()));
        self.head.extend_from_slice(head);
        self.tail.extend_from_slice(rest);
        if self.tail.len() > TAIL_BYTES {
            let excess = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..excess);
        }
    }

    /// Total characters seen, even those dropped from the bounded window.
    pub fn total_chars(&self) -> usize {
        self.chars
    }

    /// Close and return the spill file if one was created.
    pub fn take_spill(&mut self) -> Option<PathBuf> {
        self.spill.as_mut().and_then(Spill::close)
    }

    /// The captured text plus `suffix`, and the characters dropped between head and tail.
    pub fn render(&mut self, suffix: &str) -> (String, usize) {
        let flushed = self.scrubber.flush();
        if !flushed.is_empty() {
            self.push_raw(flushed.as_bytes());
        }
        let kept = self.head.len() + self.tail.len();
        // Bytes stand in for characters across the gap.
        let dropped_chars = self.total - kept;
        let mut text = String::from_utf8_lossy(&self.head).into_owned();
        text.push_str(&String::from_utf8_lossy(&self.tail));
        text.push_str(suffix);
        (text, dropped_chars)
    }
}

/// Remove spill files older than `SPILL_MAX_AGE_SECONDS` under `dir` (`out-*.log`).
pub fn prune_spills(dir: &Path, now: std::time::SystemTime) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("out-") || !name.ends_with(".log") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age.as_secs() > SPILL_MAX_AGE_SECONDS)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Incremental UTF-8 decode: a multibyte character split across reads is held until complete.
pub fn decode(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    pending.extend_from_slice(chunk);
    let mut out = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(text) => {
                out.push_str(text);
                pending.clear();
                return out;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                out.push_str(&String::from_utf8_lossy(&pending[..valid]));
                match error.error_len() {
                    None => {
                        pending.drain(..valid);
                        return out;
                    }
                    Some(bad) => {
                        out.push('\u{fffd}');
                        pending.drain(..valid + bad);
                    }
                }
            }
        }
    }
}

pub fn strip_ansi(text: &str) -> String {
    static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]",
        )
        .expect("ansi pattern")
    });
    ANSI.replace_all(text, "").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collector_scrubs_exact_values_before_head_tail_boundaries() {
        let scope = "exec-collector-boundary-test";
        hermes_config::vault::clear_secret_values_for(scope);
        let secret = "boundary-secret-abcdef";
        hermes_config::vault::register_secret_value_for(scope, secret);
        let mut collector =
            Collector::with_scrubber(None, ExactValueStreamScrubber::for_scope(scope));
        // Put the value across both a chunk boundary and the head/tail cut points.
        collector.push(&vec![b'x'; 79_990]);
        collector.push(b"boundary-sec");
        collector.push(b"ret-abcdef");
        collector.push(&vec![b'z'; 250_000]);
        let (rendered, _) = collector.render("");
        assert!(!rendered.contains("boundary-sec"), "leaked fragment");
        assert!(!rendered.contains(secret), "leaked secret");
        assert!(rendered.contains("«redacted"), "{rendered:.200}");
        hermes_config::vault::clear_secret_values_for(scope);
    }

    #[test]
    fn spill_is_lazy_and_keeps_full_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out-test.log");
        let mut collector = Collector::with_spill(Some(path.clone()));
        collector.push(b"small");
        assert!(!path.exists());
        assert_eq!(collector.take_spill(), None);
        let payload = "a".repeat(150_000);
        collector.push(payload.as_bytes());
        collector.push(b"MIDDLE");
        collector.push("z".repeat(150_000).as_bytes());
        let spill = collector.take_spill().unwrap();
        let text = std::fs::read_to_string(spill).unwrap();
        assert!(text.contains("MIDDLE"));
        assert!(text.starts_with("small"));
        assert!(text.ends_with("zzzz"));
        assert!(collector.total_chars() > 300_000);
    }

    #[test]
    fn spill_caps_runaway_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out-cap.log");
        let mut collector = Collector::with_spill(Some(path.clone()));
        let chunk = "x".repeat(200_000);
        for _ in 0..30 {
            collector.push(chunk.as_bytes());
        }
        let spill = collector.take_spill().unwrap();
        let text = std::fs::read_to_string(spill).unwrap();
        assert!(text.contains("spill capped at 5,000,000 chars"));
        assert!(text.len() < 5_100_000);
    }

    #[test]
    fn prune_spills_removes_only_old_out_logs() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("out-1-2-dead.log");
        let fresh = dir.path().join("out-1-2-fresh.log");
        let other = dir.path().join("keep.txt");
        std::fs::write(&stale, "old").unwrap();
        std::fs::write(&fresh, "new").unwrap();
        std::fs::write(&other, "other").unwrap();
        let now = std::time::SystemTime::now();
        let old = now - std::time::Duration::from_secs(SPILL_MAX_AGE_SECONDS + 60);
        std::fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(old)
            .unwrap();
        prune_spills(dir.path(), now);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists());
    }

    #[cfg(unix)]
    #[test]
    fn spill_refuses_planted_symlink_and_creates_private_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "safe").unwrap();
        let path = dir.path().join("out-symlink.log");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let mut collector = Collector::with_spill(Some(path.clone()));
        collector.push("x".repeat(300_000).as_bytes());
        assert_eq!(collector.take_spill(), None, "existing path is not reused");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "safe");

        let created = dir.path().join("out-private.log");
        let mut collector = Collector::with_spill(Some(created.clone()));
        collector.push("y".repeat(300_000).as_bytes());
        let spill = collector.take_spill().expect("spill created");
        let mode = std::fs::metadata(&spill).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
