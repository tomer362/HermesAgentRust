//! Pure presentation helpers for the rich TUI chrome: queue windowing, agent
//! ids/glyphs, goal/loop countdowns, context gauge, compact numbers and the
//! deterministic activity spinner used in the footer and tests.

pub const QUEUE_WINDOW: usize = 3;
pub const AGENTS_DOCK_MAX_ROWS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueWindow {
    pub start: usize,
    pub end: usize,
    pub show_lead: bool,
    pub show_tail: bool,
}

/// Upstream `getQueueWindow`: show up to three queued rows around the row
/// currently being edited, with leading/trailing ellipsis cues.
pub fn queue_window(queue_len: usize, queue_edit_idx: Option<usize>) -> QueueWindow {
    let start = match queue_edit_idx {
        None => 0,
        Some(index) => index
            .saturating_sub(1)
            .min(queue_len.saturating_sub(QUEUE_WINDOW)),
    };
    let end = queue_len.min(start + QUEUE_WINDOW);
    QueueWindow {
        start,
        end,
        show_lead: start > 0,
        show_tail: end < queue_len,
    }
}

/// Shortest unambiguous prefix of an agent id, floored at four characters so
/// the token shown in the dock is safe to type back for steering.
pub fn short_agent_id(id: &str, all: &[String]) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 4 {
        return id.to_owned();
    }
    for length in 4..chars.len() {
        let prefix: String = chars[..length].iter().collect();
        if !all
            .iter()
            .any(|other| other != id && other.starts_with(&prefix))
        {
            return prefix;
        }
    }
    id.to_owned()
}

pub fn agent_status_glyph(status: &str) -> &'static str {
    match status {
        "running" => "●",
        "queued" | "dispatched" => "○",
        "finalizing" => "◐",
        "completed" | "done" => "✓",
        "interrupted" | "cancelled" => "■",
        "rejected" => "⊘",
        "failed" => "✗",
        "timeout" => "⌛",
        "error" => "⚠",
        _ => "·",
    }
}

pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Rounded-up countdown matching upstream `countdown`: seconds under a minute,
/// whole minutes until the last minute, then hours + minutes.
pub fn countdown(seconds: f64) -> String {
    let left = seconds.max(0.0).ceil() as u64;
    if left < 60 {
        return format!("{left}s");
    }
    let minutes = left.div_ceil(60);
    let hours = minutes / 60;
    if hours > 0 {
        format!("{hours}h{:02}m", minutes % 60)
    } else {
        format!("{minutes}m")
    }
}

pub fn compact_number(value: u64) -> String {
    if value >= 1_000_000 {
        let millions = value as f64 / 1_000_000.0;
        if (millions.fract()).abs() < 0.05 {
            format!("{}M", millions.round() as u64)
        } else {
            format!("{millions:.1}M")
        }
    } else if value >= 1_000 {
        let thousands = value as f64 / 1_000.0;
        if (thousands.fract()).abs() < 0.05 {
            format!("{}k", thousands.round() as u64)
        } else {
            format!("{thousands:.1}k")
        }
    } else {
        value.to_string()
    }
}

pub fn context_bar(percent: f64, width: usize) -> String {
    let width = width.max(1);
    let filled = ((percent.clamp(0.0, 100.0) / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// Busy-indicator styles matching upstream `INDICATOR_STYLES`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndicatorStyle {
    Ascii,
    Emoji,
    Kaomoji,
    #[default]
    Unicode,
}

impl IndicatorStyle {
    pub const ALL: [&'static str; 4] = ["ascii", "emoji", "kaomoji", "unicode"];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ascii" => Some(Self::Ascii),
            "emoji" => Some(Self::Emoji),
            "kaomoji" => Some(Self::Kaomoji),
            "unicode" | "braille" => Some(Self::Unicode),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ascii => "ascii",
            Self::Emoji => "emoji",
            Self::Kaomoji => "kaomoji",
            Self::Unicode => "unicode",
        }
    }
}

/// English kaomoji faces (upstream `content.faces`).
pub const KAOMOJI_FACES: &[&str] = &[
    "(｡•́︿•̀｡)",
    "(◔_◔)",
    "(¬‿¬)",
    "( •_•)>⌐■-■",
    "(⌐■_■)",
    "(´･_･`)",
    "◉_◉",
    "(°ロ°)",
    "( ˘⌣˘)♡",
    "ヽ(>∀<☆)☆",
    "٩(๑❛ᴗ❛๑)۶",
    "(⊙_⊙)",
    "(¬_¬)",
    "( ͡° ͜ʖ ͡°)",
    "ಠ_ಠ",
];
const EMOJI_FRAMES: &[&str] = &["☤ ", "🌀", "🤔", "✨", "🍵", "🔮"];
const ASCII_FRAMES: &[&str] = &["|", "/", "-", "\\"];

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ACTIVITY_VERBS: &[&str] = &[
    "pondering",
    "contemplating",
    "musing",
    "cogitating",
    "ruminating",
    "deliberating",
    "mulling",
    "reflecting",
    "processing",
    "reasoning",
    "analyzing",
    "computing",
    "synthesizing",
    "formulating",
    "brainstorming",
];

pub fn activity_frame(now_ms: u64) -> &'static str {
    SPINNER_FRAMES[((now_ms / 120) as usize) % SPINNER_FRAMES.len()]
}

pub fn activity_verb(now_ms: u64) -> &'static str {
    ACTIVITY_VERBS[((now_ms / 2500) as usize) % ACTIVITY_VERBS.len()]
}

/// Style-aware busy indicator. `Unicode` preserves the original port output
/// (braille frame + rotating verb), while `Kaomoji`/`Emoji`/`Ascii` use
/// upstream frame sets and cadences.
pub fn activity_indicator_for(
    style: IndicatorStyle,
    now_ms: u64,
    started_ms: Option<u64>,
    running: bool,
) -> String {
    if !running {
        return "ready".to_owned();
    }
    let frame = match style {
        IndicatorStyle::Ascii => ASCII_FRAMES[((now_ms / 100) as usize) % ASCII_FRAMES.len()],
        IndicatorStyle::Emoji => EMOJI_FRAMES[((now_ms / 600) as usize) % EMOJI_FRAMES.len()],
        IndicatorStyle::Kaomoji => {
            let frames = KAOMOJI_FACES;
            frames[((now_ms / 2500) as usize) % frames.len()]
        }
        IndicatorStyle::Unicode => activity_frame(now_ms),
    };
    let mut text = format!("{frame} {}…", activity_verb(now_ms));
    if let Some(started) = started_ms {
        let elapsed = now_ms.saturating_sub(started) as f64 / 1000.0;
        text.push_str(&format!(" · {}", format_duration(elapsed)));
    }
    text
}

/// Footer busy indicator: spinner + rotating verb + optional elapsed clock.
pub fn activity_indicator(now_ms: u64, started_ms: Option<u64>, running: bool) -> String {
    activity_indicator_for(IndicatorStyle::Unicode, now_ms, started_ms, running)
}

/// Whether the prompt cache is live at `now_ms` (true before `warm_until`
/// seconds epoch, false at/after it, `None` when unknown).
pub fn prompt_cache_live(warm_until: Option<f64>, now_ms: u64) -> Option<bool> {
    warm_until
        .filter(|value| value.is_finite())
        .map(|warm_until| (now_ms as f64 / 1000.0) < warm_until)
}

/// Prompt-cache time-left label matching upstream `promptCacheTimeLeft`:
/// whole minutes (`4m`, `1h 5m`), `<1m` in the last minute.
pub fn prompt_cache_time_left(warm_until: f64, now_ms: u64) -> String {
    let remaining = (warm_until - now_ms as f64 / 1000.0).floor() as i64;
    if remaining < 60 {
        return "<1m".to_owned();
    }
    let minutes = (remaining / 60) % 60;
    let hours = remaining / 3600;
    if hours > 0 {
        if minutes > 0 {
            format!("{hours}h {minutes}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{minutes}m")
    }
}

/// Footer prompt-cache status (`● live 4m` / `○ cold`), or `None` when the
/// window is unknown.
pub fn prompt_cache_status(warm_until: Option<f64>, now_ms: u64) -> Option<(String, bool)> {
    let live = prompt_cache_live(warm_until, now_ms)?;
    let value = warm_until?;
    if live {
        Some((
            format!("● live {}", prompt_cache_time_left(value, now_ms)),
            true,
        ))
    } else {
        Some(("○ cold".to_owned(), false))
    }
}

/// Compact battery label: bolt while charging, else battery glyph; `--` for
/// an unknown percent.
pub fn battery_label(percent: Option<u8>, plugged: Option<bool>) -> String {
    let icon = if plugged == Some(true) { "⚡" } else { "🔋" };
    format!(
        "{icon} {}%",
        percent
            .map(|value| value.to_string())
            .unwrap_or_else(|| "--".to_owned())
    )
}

/// Bounded picker window `(start, end)` for `total` visible rows: keeps the
/// selected row on screen without materializing off-screen formatting work.
pub fn picker_window(total: usize, selected: usize, height: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let available = height.max(1);
    let selected = selected.min(total - 1);
    let start = (selected + 1)
        .saturating_sub(available)
        .min(total.saturating_sub(available));
    (start, (start + available).min(total))
}

/// Best-effort local git branch lookup for the status bar: walks up from
/// `cwd` to the nearest `.git` (directory or worktree gitfile), reads `HEAD`,
/// and returns the branch name (or a short detached commit id). Pure file I/O
/// with no subprocess, bounded to a small number of ancestors.
pub fn git_branch_for_dir(cwd: &str) -> Option<String> {
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return None;
    }
    let mut current = std::path::PathBuf::from(cwd);
    for _ in 0..64 {
        let dot_git = current.join(".git");
        if let Ok(metadata) = std::fs::symlink_metadata(&dot_git) {
            let git_dir = if metadata.is_dir() {
                Some(dot_git)
            } else if metadata.is_file() {
                std::fs::read_to_string(&dot_git).ok().and_then(|raw| {
                    let path = raw.trim().strip_prefix("gitdir:")?.trim();
                    let path = std::path::Path::new(path);
                    Some(if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        current.join(path)
                    })
                })
            } else {
                None
            };
            if let Some(git_dir) = git_dir {
                let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
                let head = head.trim();
                if let Some(reference) = head.strip_prefix("ref:") {
                    let reference = reference.trim();
                    return Some(
                        reference
                            .strip_prefix("refs/heads/")
                            .unwrap_or(reference)
                            .to_owned(),
                    );
                }
                if !head.is_empty() {
                    return Some(head.chars().take(12).collect());
                }
                return None;
            }
        }
        if !current.pop() {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_window_follows_the_edited_row_with_bounded_rows() {
        let window = queue_window(5, None);
        assert_eq!((window.start, window.end), (0, 3));
        assert!(!window.show_lead);
        assert!(window.show_tail);

        let window = queue_window(5, Some(2));
        assert_eq!((window.start, window.end), (1, 4));
        assert!(window.show_lead && window.show_tail);

        let window = queue_window(5, Some(4));
        assert_eq!((window.start, window.end), (2, 5));
        assert!(window.show_lead);
        assert!(!window.show_tail);

        let window = queue_window(2, Some(1));
        assert_eq!((window.start, window.end), (0, 2));
    }

    #[test]
    fn agent_ids_are_short_but_unambiguous() {
        let ids = vec!["abcd1".to_owned(), "abcd2".to_owned(), "wxyz".to_owned()];
        assert_eq!(short_agent_id("abcd1", &ids), "abcd1");
        assert_eq!(short_agent_id("wxyz", &ids), "wxyz");
        let ids = vec!["agent-alpha".to_owned(), "agent-beta".to_owned()];
        assert_eq!(short_agent_id("agent-alpha", &ids), "agent-a");
        assert_eq!(agent_status_glyph("running"), "●");
        assert_eq!(agent_status_glyph("interrupted"), "■");
        assert_eq!(agent_status_glyph("unknown"), "·");
    }

    #[test]
    fn countdown_context_spinner_and_numbers_are_deterministic() {
        assert_eq!(countdown(44.0 * 60.0), "44m");
        assert_eq!(countdown(44.2 * 60.0), "45m");
        assert_eq!(countdown(59.0), "59s");
        assert_eq!(countdown(59.2), "1m");
        assert_eq!(countdown(61.0), "2m");
        assert_eq!(countdown(65.0 * 60.0), "1h05m");
        assert_eq!(format_duration(62.0), "1m 02s");
        assert_eq!(compact_number(200_000), "200k");
        assert_eq!(compact_number(1_500), "1.5k");
        assert_eq!(context_bar(50.0, 4), "██░░");
        assert_eq!(context_bar(100.0, 4), "████");
        assert_eq!(activity_frame(0), "⠋");
        assert_eq!(activity_verb(0), "pondering");
        assert_eq!(
            activity_indicator(3_000, Some(1_000), true),
            format!("{} {}… · 2s", activity_frame(3_000), activity_verb(3_000))
        );
        assert_eq!(activity_indicator(3_000, None, false), "ready");
    }

    #[test]
    fn git_branch_detects_repo_worktree_gitfile_and_detached_head() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let nested = repo.join("src/nested");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/demo\n").unwrap();
        assert_eq!(
            git_branch_for_dir(&nested.to_string_lossy()),
            Some("feat/demo".to_owned())
        );

        let worktree = dir.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let gitdir = repo.join(".git/worktrees/demo");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "0123456789abcdef\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(
            git_branch_for_dir(&worktree.to_string_lossy()),
            Some("0123456789ab".to_owned())
        );
        assert_eq!(git_branch_for_dir(""), None);
    }

    #[test]
    fn activity_indicator_styles_use_upstream_faces_and_cadences() {
        assert_eq!(
            IndicatorStyle::parse("kaomoji"),
            Some(IndicatorStyle::Kaomoji)
        );
        assert_eq!(IndicatorStyle::parse("ASCII"), Some(IndicatorStyle::Ascii));
        assert_eq!(IndicatorStyle::parse("bogus"), None);
        assert_eq!(
            IndicatorStyle::ALL,
            ["ascii", "emoji", "kaomoji", "unicode"]
        );
        let kaomoji = activity_indicator_for(IndicatorStyle::Kaomoji, 2_500, Some(1_500), true);
        assert!(kaomoji.starts_with("(◔_◔) contemplating…"), "{kaomoji}");
        assert!(kaomoji.ends_with(" · 1s"), "{kaomoji}");
        let emoji = activity_indicator_for(IndicatorStyle::Emoji, 600, None, true);
        assert!(emoji.starts_with("🌀 "), "{emoji}");
        let ascii = activity_indicator_for(IndicatorStyle::Ascii, 200, None, true);
        assert!(ascii.starts_with("- "), "{ascii}");
        assert_eq!(
            activity_indicator_for(IndicatorStyle::Kaomoji, 0, None, false),
            "ready"
        );
        // Legacy unicode helper output is byte-identical to `activity_indicator`.
        assert_eq!(
            activity_indicator(3_000, Some(1_000), true),
            activity_indicator_for(IndicatorStyle::Unicode, 3_000, Some(1_000), true)
        );
    }

    #[test]
    fn prompt_cache_timer_and_battery_labels_are_deterministic() {
        assert_eq!(prompt_cache_live(Some(100.0), 99_999), Some(true));
        assert_eq!(prompt_cache_live(Some(100.0), 100_000), Some(false));
        assert_eq!(prompt_cache_live(Some(0.0), 0), Some(false));
        assert_eq!(prompt_cache_live(None, 0), None);
        assert_eq!(prompt_cache_time_left(100.0, 0), "1m");
        assert_eq!(prompt_cache_time_left(159.0, 0), "2m");
        assert_eq!(prompt_cache_time_left(160.0, 0), "2m");
        assert_eq!(prompt_cache_time_left(3_600.0 + 300.0, 0), "1h 5m");
        assert_eq!(prompt_cache_time_left(3_600.0, 0), "1h");
        assert_eq!(prompt_cache_time_left(40.0, 0), "<1m");
        assert_eq!(
            prompt_cache_status(Some(100.0), 1_000).unwrap(),
            ("● live 1m".to_owned(), true)
        );
        assert_eq!(
            prompt_cache_status(Some(0.0), 0).unwrap(),
            ("○ cold".to_owned(), false)
        );
        assert_eq!(prompt_cache_status(None, 0), None);
        assert_eq!(battery_label(Some(42), Some(true)), "⚡ 42%");
        assert_eq!(battery_label(Some(42), Some(false)), "🔋 42%");
        assert_eq!(battery_label(None, None), "🔋 --%");
    }

    #[test]
    fn picker_window_keeps_selection_visible_in_large_lists() {
        let (start, end) = picker_window(10_000, 0, 10);
        assert_eq!((start, end), (0, 10));
        let (start, end) = picker_window(10_000, 5_000, 10);
        assert_eq!(start, 4_991);
        assert_eq!(end, 5_001);
        let (start, end) = picker_window(10_000, 9_999, 10);
        assert_eq!((start, end), (9_990, 10_000));
        assert_eq!(picker_window(3, 2, 10), (0, 3));
        assert_eq!(picker_window(0, 0, 10), (0, 0));
    }
}
