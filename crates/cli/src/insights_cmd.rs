//! `hermes insights` — ports `InsightsEngine.format_terminal` and `cmd_insights`
//! (`hermes_cli/main_agent_cmds.py`).

use std::path::Path;

use chrono::{Local, TimeZone};
use hermes_sqlite::{
    InsightsReport, day_label, format_duration_compact, insights_report, thousands,
};

/// `format_cost_label`: zero is `$0.00`, sub-cent keeps four places, never reads as zero.
fn cost_label(amount: f64) -> String {
    if amount == 0.0 {
        "$0.00".to_owned()
    } else if amount < 0.01 {
        let label = format!("~${amount:.4}");
        if label == "~$0.0000" {
            "~$<0.0001".to_owned()
        } else {
            label
        }
    } else {
        format!("~${amount:.2}")
    }
}

fn hour12(hour: u32) -> String {
    format!(
        "{}{}",
        if hour.is_multiple_of(12) {
            12
        } else {
            hour % 12
        },
        if hour < 12 { "AM" } else { "PM" }
    )
}

fn bar_chart(values: &[u64], max_width: u64) -> Vec<String> {
    let peak = values.iter().copied().max().unwrap_or(1);
    values
        .iter()
        .map(|value| {
            if peak == 0 || *value == 0 {
                String::new()
            } else {
                "\u{2588}"
                    .repeat(((*value as f64 / peak as f64 * max_width as f64) as usize).max(1))
            }
        })
        .collect()
}

fn section(title: &str) -> [String; 2] {
    [format!("  {title}"), format!("  {}", "\u{2500}".repeat(56))]
}

fn truncate(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

fn long_date(stamp: f64) -> String {
    Local
        .timestamp_opt(stamp as i64, 0)
        .single()
        .map_or_else(|| "?".to_owned(), |at| at.format("%b %d, %Y").to_string())
}

/// `format_terminal`.
pub fn format_terminal(report: &InsightsReport) -> String {
    if report.empty {
        let source = report
            .source_filter
            .as_deref()
            .map(|source| format!(" (source: {source})"))
            .unwrap_or_default();
        return format!(
            "  No sessions found in the last {} days{source}.",
            report.days
        );
    }
    let o = &report.overview;
    let mut period = format!("Last {} days", report.days);
    if let Some(source) = &report.source_filter {
        period.push_str(&format!(" ({source})"));
    }
    let padding = 58usize.saturating_sub(period.chars().count() + 2);
    let left = padding / 2;
    let mut lines: Vec<String> = vec![
        String::new(),
        format!("  \u{2554}{}\u{2557}", "\u{2550}".repeat(58)),
        "  \u{2551}                    \u{1f4ca} Hermes Insights                    \u{2551}"
            .to_owned(),
        format!(
            "  \u{2551}{} {period} {}\u{2551}",
            " ".repeat(left),
            " ".repeat(padding - left)
        ),
        format!("  \u{255a}{}\u{255d}", "\u{2550}".repeat(58)),
        String::new(),
    ];
    if let (Some(start), Some(end)) = (o.date_range_start, o.date_range_end) {
        lines.push(format!(
            "  Period: {} \u{2014} {}",
            long_date(start),
            long_date(end)
        ));
        lines.push(String::new());
    }
    lines.extend(section("\u{1f4cb} Overview"));
    lines.push(format!(
        "  Sessions:          {:<12}  Messages:        {}",
        o.total_sessions,
        thousands(o.total_messages)
    ));
    lines.push(format!(
        "  Tool calls:        {:<12}  User messages:   {}",
        thousands(o.total_tool_calls),
        thousands(o.user_messages)
    ));
    lines.push(format!(
        "  Input tokens:      {:<12}  Output tokens:   {}",
        thousands(o.total_input_tokens),
        thousands(o.total_output_tokens)
    ));
    lines.push(format!(
        "  Total tokens:      {}",
        thousands(o.total_tokens)
    ));
    if o.total_hours > 0.0 {
        lines.push(format!(
            "  Active time:       ~{:<11}  Avg session:     ~{}",
            format_duration_compact(o.total_hours * 3600.0),
            format_duration_compact(o.avg_session_duration)
        ));
    }
    lines.push(format!(
        "  Avg msgs/session:  {:.1}",
        o.avg_messages_per_session
    ));
    lines.push(String::new());

    let mut cost_lines = Vec::new();
    if o.estimated_cost > 0.0 {
        cost_lines.push(format!(
            "  Estimated:          {}",
            cost_label(o.estimated_cost)
        ));
    }
    if o.included_cost_sessions > 0 {
        cost_lines.push(format!(
            "  Included:           {} session(s) (subscription \u{2014} no provider invoice)",
            o.included_cost_sessions
        ));
    }
    if o.unknown_cost_sessions > 0 {
        cost_lines.push(format!(
            "  Unknown:            {} session(s) (no pricing data)",
            o.unknown_cost_sessions
        ));
    }
    if !cost_lines.is_empty() {
        lines.extend(section("\u{1f4b0} Cost"));
        lines.extend(cost_lines);
        lines.push(String::new());
    }
    if !report.models.is_empty() {
        lines.extend(section("\u{1f916} Models Used"));
        lines.push(format!(
            "  {:<30} {:>8} {:>12}",
            "Model", "Sessions", "Tokens"
        ));
        for model in &report.models {
            lines.push(format!(
                "  {:<30} {:>8} {:>12}",
                truncate(&model.model, 28),
                model.sessions,
                thousands(model.total_tokens)
            ));
        }
        lines.push(String::new());
    }
    let platforms = &report.platforms;
    if platforms.len() > 1 || platforms.first().is_some_and(|p| p.platform != "cli") {
        lines.extend(section("\u{1f4f1} Platforms"));
        lines.push(format!(
            "  {:<14} {:>8} {:>10} {:>14}",
            "Platform", "Sessions", "Messages", "Tokens"
        ));
        for platform in platforms {
            lines.push(format!(
                "  {:<14} {:>8} {:>10} {:>14}",
                platform.platform,
                platform.sessions,
                thousands(platform.messages),
                thousands(platform.total_tokens)
            ));
        }
        lines.push(String::new());
    }
    if !report.tools.is_empty() {
        lines.extend(section("\u{1f527} Top Tools"));
        lines.push(format!("  {:<28} {:>8} {:>8}", "Tool", "Calls", "%"));
        for tool in report.tools.iter().take(15) {
            lines.push(format!(
                "  {:<28} {:>8} {:>7.1}%",
                tool.tool,
                thousands(tool.count),
                tool.percentage
            ));
        }
        if report.tools.len() > 15 {
            lines.push(format!("  ... and {} more tools", report.tools.len() - 15));
        }
        lines.push(String::new());
    }
    if !report.skills.top_skills.is_empty() {
        lines.extend(section("\u{1f9e0} Top Skills"));
        lines.push(format!(
            "  {:<28} {:>7} {:>7} {:>11}",
            "Skill", "Loads", "Edits", "Last used"
        ));
        for skill in report.skills.top_skills.iter().take(10) {
            let last = skill
                .last_used_at
                .map_or_else(|| "\u{2014}".to_owned(), |stamp| day_label(Some(stamp)));
            lines.push(format!(
                "  {:<28} {:>7} {:>7} {:>11}",
                truncate(&skill.skill, 28),
                thousands(skill.view_count),
                thousands(skill.manage_count),
                last
            ));
        }
        lines.push(format!(
            "  Distinct skills: {}  Loads: {}  Edits: {}",
            report.skills.distinct_skills_used,
            thousands(report.skills.total_skill_loads),
            thousands(report.skills.total_skill_edits)
        ));
        lines.push(String::new());
    }
    let activity = &report.activity;
    if !activity.by_day.is_empty() {
        lines.extend(section("\u{1f4c5} Activity Patterns"));
        let counts = activity.by_day.iter().map(|d| d.1).collect::<Vec<_>>();
        for (bar, (day, count)) in bar_chart(&counts, 15).iter().zip(&activity.by_day) {
            lines.push(format!("  {day}  {bar:<15} {count}"));
        }
        lines.push(String::new());
        let mut busy: Vec<&(u32, u64)> = activity.by_hour.iter().filter(|h| h.1 > 0).collect();
        busy.sort_by_key(|a| std::cmp::Reverse(a.1));
        if !busy.is_empty() {
            let hours = busy
                .iter()
                .take(5)
                .map(|(hour, count)| format!("{} ({count})", hour12(*hour)))
                .collect::<Vec<_>>();
            lines.push(format!("  Peak hours: {}", hours.join(", ")));
        }
        if activity.active_days > 0 {
            lines.push(format!("  Active days: {}", activity.active_days));
        }
        if activity.max_streak > 1 {
            lines.push(format!(
                "  Best streak: {} consecutive days",
                activity.max_streak
            ));
        }
        lines.push(String::new());
    }
    if !report.top_sessions.is_empty() {
        lines.extend(section("\u{1f3c6} Notable Sessions"));
        for top in &report.top_sessions {
            lines.push(format!(
                "  {:<20} {:<18} ({}, {})",
                top.label, top.value, top.date, top.session_id
            ));
        }
        lines.push(String::new());
    }
    lines.join("\n")
}

/// `cmd_insights`: errors print one localized line on stdout and exit 0, as upstream does.
pub async fn run(root: &Path, days: i64, source: Option<String>) -> anyhow::Result<()> {
    if !root.join("sessions.sqlite3").is_file() {
        println!("  No session data yet.");
        return Ok(());
    }
    let root = root.to_owned();
    if days < 0 {
        // A negative window puts the cutoff in the future, so nothing matches.
        let source = source
            .map(|source| format!(" (source: {source})"))
            .unwrap_or_default();
        println!("  No sessions found in the last {days} days{source}.");
        return Ok(());
    }
    let window = u32::try_from(days).unwrap_or(u32::MAX);
    let report = tokio::task::spawn_blocking(move || {
        insights_report(&root, window, source.as_deref())
            .map(|mut report| {
                report.days = window;
                report
            })
            .map_err(|error| error.to_string())
    })
    .await?;
    match report {
        Ok(report) => println!("{}", format_terminal(&report)),
        Err(error) => println!("Error generating insights: {error}"),
    }
    Ok(())
}
