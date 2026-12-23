//! Repetition-loop detection for model output (`agent/repetition_guard.py`).
//!
//! A model stuck in a degenerate loop can spend its whole output budget echoing one fragment.
//! These checks are deliberately conservative: only long verbatim repeats covering a majority
//! of the text trip them. Offsets are in characters, like upstream's string indexing.

use std::collections::HashMap;

/// `MIN_FRAGMENT_LENGTH`: below this the check never runs.
pub const MIN_FRAGMENT_LENGTH: usize = 400;
/// `_REPEAT_WINDOW`.
const REPEAT_WINDOW: usize = 60;
/// `_MIN_REPEAT_COUNT`.
const MIN_REPEAT_COUNT: usize = 5;
/// `_DOMINANCE_RATIO` is one half, kept integral as `2 * covered >= n`.
/// Anchor sampling bounds.
const MAX_ANCHOR_SAMPLES: usize = 32;
const MAX_ANCHOR_MATCHES: usize = 8;
/// `STOP_PATH_MIN_CHARS`: a completed answer is only discarded at runaway scale.
pub const STOP_PATH_MIN_CHARS: usize = 16_000;
/// `_STREAM_TAIL_CHARS`.
const STREAM_TAIL_CHARS: usize = 4 * STOP_PATH_MIN_CHARS;

/// What an interrupt checkpoint says instead of a repetition-dominated partial.
pub const REPETITION_LOOP_INTERRUPTED: &str =
    "[the reply degenerated into a repetition loop and was interrupted]";

/// `is_repetition_dominated`: a contiguous run of at least five exact repetitions covers at
/// least half of `text`. Fail-open for short input.
pub fn is_repetition_dominated(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n < MIN_FRAGMENT_LENGTH {
        return false;
    }
    line_repetition_dominated(text, n)
        || window_count_dominated(&chars)
        || periodic_run_dominated(&chars)
}

fn window_count_dominated(chars: &[char]) -> bool {
    let n = chars.len();
    let needed = MIN_REPEAT_COUNT.max(n.div_ceil(2 * REPEAT_WINDOW));
    let mut counts: HashMap<&[char], usize> = HashMap::new();
    for i in 0..=(n - REPEAT_WINDOW) {
        let c = counts.entry(&chars[i..i + REPEAT_WINDOW]).or_insert(0);
        *c += 1;
        if *c >= needed {
            return true;
        }
    }
    false
}

fn find_from(chars: &[char], needle: &[char], from: usize) -> Option<usize> {
    if from + needle.len() > chars.len() {
        return None;
    }
    (from..=chars.len() - needle.len()).find(|&i| &chars[i..i + needle.len()] == needle)
}

fn periodic_run_dominated(chars: &[char]) -> bool {
    let n = chars.len();
    let window = REPEAT_WINDOW;
    let Some(max_start) = n.checked_sub(window).filter(|m| *m >= 1) else {
        return false;
    };
    let step = ((max_start + MAX_ANCHOR_SAMPLES - 2) / (MAX_ANCHOR_SAMPLES - 1)).max(1);
    let mut starts: Vec<usize> = (0..=max_start).step_by(step).collect();
    if starts.last() != Some(&max_start) {
        starts.push(max_start);
    }
    let mut rejected: Vec<(usize, usize, usize)> = Vec::new();
    for start in starts {
        let anchor = &chars[start..start + window];
        let mut search_from = start + 1;
        for _ in 0..MAX_ANCHOR_MATCHES {
            let Some(found) = find_from(chars, anchor, search_from) else {
                break;
            };
            let period = found - start;
            search_from = found + 1;
            if rejected
                .iter()
                .any(|&(lo, hi, p)| lo <= start && start < hi && period % p == 0)
            {
                continue;
            }
            let (left, right) = expand_run(chars, start, period, window);
            let len = right - left;
            if len >= MIN_REPEAT_COUNT * period && len * 2 >= n {
                return true;
            }
            rejected.push((left, right, period));
        }
    }
    false
}

fn expand_run(chars: &[char], start: usize, period: usize, matched: usize) -> (usize, usize) {
    let n = chars.len();
    let mut left = start;
    while left > 0 && chars[left - 1] == chars[left - 1 + period] {
        left -= 1;
    }
    let mut right = start + matched;
    while right + period < n && chars[right] == chars[right + period] {
        right += 1;
    }
    (left, right + period)
}

fn line_repetition_dominated(text: &str, n: usize) -> bool {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        *counts.entry(line).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .any(|(line, c)| c >= MIN_REPEAT_COUNT && c * line.chars().count() * 2 >= n)
}

/// `is_runaway_repetition`: also require that at most half of the non-empty lines are distinct.
pub fn is_runaway_repetition(text: &str) -> bool {
    if !is_repetition_dominated(text) {
        return false;
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < MIN_REPEAT_COUNT {
        return true;
    }
    let distinct: std::collections::HashSet<&str> = lines.iter().copied().collect();
    distinct.len() * 2 <= lines.len()
}

/// `RunawayStreamWatch`: the stop-path criterion applied while one channel streams.
pub struct RunawayStreamWatch {
    text: String,
    chars: usize,
    next_check: usize,
}

impl Default for RunawayStreamWatch {
    fn default() -> Self {
        Self::new()
    }
}

impl RunawayStreamWatch {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            chars: 0,
            next_check: STOP_PATH_MIN_CHARS,
        }
    }

    /// Add one delta; true once the channel has become a runaway loop.
    pub fn feed(&mut self, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        self.text.push_str(delta);
        self.chars += delta.chars().count();
        if self.chars < self.next_check {
            return false;
        }
        self.next_check = self.chars + self.chars.min(STREAM_TAIL_CHARS);
        let total = self.text.chars().count();
        if total > STREAM_TAIL_CHARS {
            let skip = total - STREAM_TAIL_CHARS;
            let cut = self
                .text
                .char_indices()
                .nth(skip)
                .map_or(self.text.len(), |(i, _)| i);
            self.text.drain(..cut);
        }
        is_runaway_repetition(&self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_never_dominated() {
        assert!(!is_repetition_dominated(&"ab ".repeat(100)));
    }

    #[test]
    fn echoed_line_is_dominated() {
        let text = "I will now call the tool again please.\n".repeat(20);
        assert!(is_repetition_dominated(&text));
        assert!(is_runaway_repetition(&text));
    }

    #[test]
    fn single_line_loop_with_noise_is_dominated() {
        let unit = "the quick brown fox jumps over the lazy dog and keeps running ";
        let text = unit.repeat(12);
        assert!(is_repetition_dominated(&text));
        assert!(is_runaway_repetition(&text));
    }

    #[test]
    fn long_periodic_unit_is_dominated() {
        let unit = "alpha line one\nbeta line two is longer than the first\ngamma line three closes the unit of text\n";
        assert!(is_repetition_dominated(&unit.repeat(8)));
    }

    #[test]
    fn varied_prose_is_not_dominated() {
        let text: String = (0..80)
            .map(|i| {
                format!(
                    "Sentence number {i} says something entirely different about topic {}.\n",
                    i * 7
                )
            })
            .collect();
        assert!(!is_repetition_dominated(&text));
    }

    #[test]
    fn distinct_batch_rows_are_not_runaway() {
        let text: String = (0..300)
            .map(|i| format!("INSERT INTO accounts (id, name, email, created) VALUES ({i}, 'user{i}', 'u{i}@example.com', now());\n"))
            .collect();
        assert!(!is_runaway_repetition(&text));
    }

    #[test]
    fn stream_watch_trips_only_at_runaway_scale() {
        let mut watch = RunawayStreamWatch::new();
        let line = "looping forever and ever without end, same words again.\n";
        let mut tripped_at = None;
        for i in 0..2000 {
            if watch.feed(line) {
                tripped_at = Some(i * line.len());
                break;
            }
        }
        let at = tripped_at.expect("loop detected");
        assert!(at >= STOP_PATH_MIN_CHARS - line.len());
        let mut calm = RunawayStreamWatch::new();
        for i in 0..2000 {
            assert!(!calm.feed(&format!(
                "distinct sentence {i} about unrelated subject {}.\n",
                i * i
            )));
        }
    }
}
