use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::FileVersion;

const MAX_PATHS: usize = 1_000;
const MAX_RANGES: usize = 128;
const MAX_NOT_FOUND: usize = 500;
const NOT_FOUND_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct ReadState {
    coverage: VecDeque<(PathBuf, Coverage)>,
    pages: VecDeque<SeenPage>,
    /// Upstream `file_state` read stamps: the mtime this task last saw for a
    /// path and whether that view was partial. Refreshed by reads and by
    /// successful writes (a write is an implicit full read).
    seen: VecDeque<(PathBuf, SystemTime, bool)>,
    /// Short-TTL negative cache, namespaced by operation (`read` / `search`).
    not_found: VecDeque<(String, PathBuf, Instant, String)>,
    /// Consecutive read/search loop detection key and count. Any other tool
    /// call resets it.
    last_key: Option<String>,
    consecutive: usize,
    /// Dedup recovery generation: context compaction advances it so the first
    /// unchanged read of each page returns full content again.
    generation: u64,
    /// Patch writes applied without a full-content baseline, keyed by path and
    /// the SHA-256 of the bytes written, for blind-patch refusal wording.
    blind_patches: VecDeque<(PathBuf, [u8; 32])>,
}

struct SeenPage {
    path: PathBuf,
    offset: i64,
    limit: usize,
    version: FileVersion,
    hits: usize,
    generation: u64,
}

struct Coverage {
    version: FileVersion,
    ranges: Vec<Range<usize>>,
    complete: bool,
}

impl ReadState {
    pub(super) fn record(
        &mut self,
        path: &Path,
        version: FileVersion,
        range: Range<usize>,
        total: usize,
    ) {
        let prior = self
            .coverage
            .iter()
            .position(|(candidate, _)| candidate == path)
            .and_then(|index| self.coverage.remove(index));
        let (path, mut coverage) = match prior {
            Some((path, coverage)) if coverage.version == version => (path, coverage),
            _ => (
                path.to_owned(),
                Coverage {
                    version,
                    ranges: Vec::new(),
                    complete: false,
                },
            ),
        };
        if !coverage.complete {
            if coverage.ranges.len() == MAX_RANGES {
                coverage.ranges.clear();
            }
            coverage.ranges.push(range);
            coverage.ranges.sort_unstable_by_key(|range| range.start);
            let mut merged: Vec<Range<usize>> = Vec::with_capacity(coverage.ranges.len());
            for range in coverage.ranges.drain(..) {
                if let Some(last) = merged.last_mut()
                    && range.start <= last.end
                {
                    last.end = last.end.max(range.end);
                } else {
                    merged.push(range);
                }
            }
            coverage.complete = merged[0] == (0..total);
            if !coverage.complete {
                coverage.ranges = merged;
            }
        }
        let partial = !coverage.complete;
        let modified = coverage.version.stamp.modified.into_std();
        if coverage.complete {
            self.clear_blind_patch(&path);
        }
        if self.coverage.len() == MAX_PATHS {
            self.coverage.pop_front();
        }
        self.note_seen(&path, modified, partial);
        self.coverage.push_back((path, coverage));
    }

    pub(super) fn note_seen(&mut self, path: &Path, modified: SystemTime, partial: bool) {
        if let Some(index) = self.seen.iter().position(|(seen, ..)| seen == path) {
            self.seen.remove(index);
        } else if self.seen.len() == MAX_PATHS {
            self.seen.pop_front();
        }
        self.seen.push_back((path.to_owned(), modified, partial));
    }

    pub(super) fn seen(&self, path: &Path) -> Option<(SystemTime, bool)> {
        self.seen
            .iter()
            .find_map(|(seen, modified, partial)| (seen == path).then_some((*modified, *partial)))
    }

    pub(super) fn baseline(&self, path: &Path) -> Option<&FileVersion> {
        self.coverage.iter().find_map(|(candidate, coverage)| {
            (path == candidate && coverage.complete).then_some(&coverage.version)
        })
    }

    pub(super) fn repeat(
        &mut self,
        path: &Path,
        offset: i64,
        limit: usize,
        version: &FileVersion,
    ) -> Option<usize> {
        let generation = self.generation;
        let prior = self.pages.iter_mut().find(|page| {
            page.path == path
                && page.offset == offset
                && page.limit == limit
                && page.generation == generation
                && &page.version == version
        })?;
        prior.hits = prior.hits.saturating_add(1);
        Some(prior.hits)
    }

    pub(super) fn remember_page(
        &mut self,
        path: &Path,
        offset: i64,
        limit: usize,
        version: FileVersion,
    ) {
        if let Some(index) = self
            .pages
            .iter()
            .position(|page| page.path == path && page.offset == offset && page.limit == limit)
        {
            self.pages.remove(index);
        } else if self.pages.len() == MAX_PATHS {
            self.pages.pop_front();
        }
        self.pages.push_back(SeenPage {
            path: path.to_owned(),
            offset,
            limit,
            version,
            hits: 0,
            generation: self.generation,
        });
    }

    pub(super) fn reset_repeat_hits(&mut self) {
        for page in &mut self.pages {
            page.hits = 0;
        }
        self.last_key = None;
        self.consecutive = 0;
        self.not_found.clear();
    }

    /// Advance the dedup generation after context compaction (mirrors
    /// `reset_file_dedup`): the next read of each key serves content again.
    pub(super) fn reset_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for page in &mut self.pages {
            page.hits = 0;
        }
    }

    pub(super) fn bump_action(&mut self, key: &str) -> usize {
        if self.last_key.as_deref() == Some(key) {
            self.consecutive = self.consecutive.saturating_add(1);
        } else {
            self.last_key = Some(key.to_owned());
            self.consecutive = 1;
        }
        self.consecutive
    }

    pub(super) fn check_not_found(&mut self, op: &str, path: &Path) -> Option<(Instant, String)> {
        let entry = self
            .not_found
            .iter()
            .find(|(kind, candidate, ..)| kind == op && candidate == path)?;
        let fresh = Instant::now().duration_since(entry.2) <= NOT_FOUND_TTL;
        if fresh {
            Some((entry.2, entry.3.clone()))
        } else {
            self.not_found
                .retain(|(kind, candidate, ..)| !(kind == op && candidate == path));
            None
        }
    }

    pub(super) fn record_not_found(
        &mut self,
        op: &str,
        path: &Path,
        payload: String,
        now: Instant,
    ) {
        self.not_found
            .retain(|(kind, candidate, ..)| !(kind == op && candidate == path));
        if self.not_found.len() == MAX_NOT_FOUND {
            self.not_found.pop_front();
        }
        self.not_found
            .push_back((op.to_owned(), path.to_owned(), now, payload));
    }

    pub(super) fn clear_not_found(&mut self, op: &str, path: &Path) {
        self.not_found
            .retain(|(kind, candidate, ..)| !(kind == op && candidate == path));
    }

    /// A successful write invalidates every cached read page and miss for the path.
    pub(super) fn invalidate_path(&mut self, path: &Path) {
        self.pages.retain(|page| page.path != path);
        self.not_found
            .retain(|(_, candidate, ..)| candidate != path);
    }

    pub(super) fn note_blind_patch(&mut self, path: &Path, digest: [u8; 32]) {
        self.blind_patches
            .retain(|(candidate, _)| candidate != path);
        if self.blind_patches.len() == MAX_PATHS {
            self.blind_patches.pop_front();
        }
        self.blind_patches.push_back((path.to_owned(), digest));
    }

    pub(super) fn clear_blind_patch(&mut self, path: &Path) {
        self.blind_patches
            .retain(|(candidate, _)| candidate != path);
    }

    pub(super) fn blind_patch_digest(&self, path: &Path) -> Option<[u8; 32]> {
        self.blind_patches
            .iter()
            .find_map(|(candidate, digest)| (candidate == path).then_some(*digest))
    }
}
