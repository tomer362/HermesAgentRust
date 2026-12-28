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

/// Footer busy indicator: spinner + rotating verb + optional elapsed clock.
pub fn activity_indicator(now_ms: u64, started_ms: Option<u64>, running: bool) -> String {
    if !running {
        return "ready".to_owned();
    }
    let mut text = format!("{} {}…", activity_frame(now_ms), activity_verb(now_ms));
    if let Some(started) = started_ms {
        let elapsed = now_ms.saturating_sub(started) as f64 / 1000.0;
        text.push_str(&format!(" · {}", format_duration(elapsed)));
    }
    text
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
}
