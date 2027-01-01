//! Ratatui rendering for [`App`]. The same renderer runs against the real
//! terminal and against `TestBackend` in CI.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{
    AgentsPanelState, App, ClarifyUi, ConnectionState, ModelPickerState, PaletteRow, PanelState,
    PendingPrompt, PickerEditor, PromptKind, Role, SessionPickerState, StatusBarMode,
    StatusBarPlacement, SubagentTailView, TranscriptSearchState, short_id,
};
use crate::dock::{
    AGENTS_DOCK_MAX_ROWS, activity_indicator_for, agent_status_glyph, battery_label,
    compact_number, context_bar, format_duration, picker_window, prompt_cache_status, queue_window,
    short_agent_id,
};
use crate::markdown;
use crate::protocol::{ToolStatus, ToolTrace, truncate_chars};

const MAX_INPUT_LINES: usize = 5;
const MAX_PALETTE_ROWS: usize = 5;
const MAX_PROMPT_ROWS: u16 = 22;
const APPROVAL_COMMAND_PAGE_LINES: usize = 10;
const MAX_DOCK_ROWS: u16 = 10;
const MAX_TODO_ROWS: usize = 6;

pub fn render_app(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let panel_active = app.panel.is_some() && app.visible_prompt_index().is_none();
    let picker_active =
        app.overlay.is_some() && app.visible_prompt_index().is_none() && !panel_active;
    let prompt_index = app.visible_prompt_index();
    let palette = if prompt_index.is_none() && !picker_active && !panel_active {
        app.palette_rows()
    } else {
        Vec::new()
    };

    let footer_height = area.height.min(2);
    let body_height = area.height.saturating_sub(footer_height);
    let (footer_y, body_y) = if matches!(app.status_bar_placement, StatusBarPlacement::Top) {
        (area.y, area.y.saturating_add(footer_height))
    } else {
        (area.y.saturating_add(body_height), area.y)
    };
    let footer_area = Rect {
        x: area.x,
        y: footer_y,
        width: area.width,
        height: footer_height,
    };
    let body_area = Rect {
        x: area.x,
        y: body_y,
        width: area.width,
        height: body_height,
    };

    if panel_active {
        let body = body_area;
        match app.panel.as_ref() {
            Some(PanelState::ModelPicker(picker)) => render_model_picker(frame, body, picker, app),
            Some(PanelState::TranscriptSearch(search)) => {
                render_transcript_search(frame, body, search, app)
            }
            Some(PanelState::Agents(panel)) => render_agents_panel(frame, body, panel, app),
            Some(PanelState::Help) => render_help_panel(frame, body, app),
            None => {}
        }
        render_footer(frame, footer_area, app, FooterMode::Panel);
        return;
    }

    if picker_active {
        let body = body_area;
        if let Some(picker) = app.overlay.as_ref() {
            render_picker(frame, body, picker, app);
        }
        render_footer(frame, footer_area, app, FooterMode::Picker);
        return;
    }

    if let Some(index) = prompt_index {
        let prompt = &app.prompts[index];
        let (title, lines) =
            prompt_content(prompt, body_area.width.saturating_sub(2).max(1) as usize);
        let desired = (lines.len() as u16).saturating_add(2);
        let prompt_height = desired
            .min(body_height)
            .min(MAX_PROMPT_ROWS)
            .max(body_height.min(3));
        let main_height = body_height.saturating_sub(prompt_height);
        let main_area = Rect {
            x: body_area.x,
            y: body_area.y,
            width: body_area.width,
            height: main_height,
        };
        let prompt_area = Rect {
            x: body_area.x,
            y: body_area.y.saturating_add(main_height),
            width: body_area.width,
            height: prompt_height,
        };
        render_transcript(frame, main_area, app);
        render_prompt(frame, prompt_area, title, lines);
        render_footer(frame, footer_area, app, FooterMode::Prompt(prompt));
        return;
    }

    let palette_height = palette.len().min(MAX_PALETTE_ROWS) as u16;
    let input_lines = app.input.split('\n').count().clamp(1, MAX_INPUT_LINES) as u16;
    let dock = dock_lines(app, body_area.width as usize);
    let desired_dock = (dock.len() as u16).min(MAX_DOCK_ROWS);
    let fixed = palette_height
        .saturating_add(input_lines)
        .saturating_add(desired_dock);
    let (main_height, dock_height, palette_height, input_height) = if body_height > fixed {
        (
            body_height - fixed,
            desired_dock,
            palette_height,
            input_lines,
        )
    } else {
        let input_height = body_height.min(input_lines);
        let palette_height = body_height.saturating_sub(input_height).min(palette_height);
        let dock_height = body_height
            .saturating_sub(input_height + palette_height)
            .min(desired_dock);
        let main_height = body_height.saturating_sub(palette_height + input_height + dock_height);
        (main_height, dock_height, palette_height, input_height)
    };

    let main_area = Rect {
        x: body_area.x,
        y: body_area.y,
        width: body_area.width,
        height: main_height,
    };
    let dock_area = Rect {
        x: body_area.x,
        y: body_area.y.saturating_add(main_height),
        width: body_area.width,
        height: dock_height,
    };
    let palette_area = Rect {
        x: body_area.x,
        y: body_area
            .y
            .saturating_add(main_height)
            .saturating_add(dock_height),
        width: body_area.width,
        height: palette_height,
    };
    let input_area = Rect {
        x: body_area.x,
        y: body_area
            .y
            .saturating_add(main_height)
            .saturating_add(dock_height)
            .saturating_add(palette_height),
        width: body_area.width,
        height: input_height,
    };

    render_transcript(frame, main_area, app);
    if dock_height > 0 {
        let lines: Vec<Line<'static>> = dock.into_iter().take(dock_height as usize).collect();
        frame.render_widget(Paragraph::new(Text::from(lines)), dock_area);
    }
    if palette_height > 0 {
        render_palette(frame, palette_area, app, &palette);
    }
    if input_height > 0 {
        render_input(frame, input_area, app);
    }
    render_footer(frame, footer_area, app, FooterMode::Chat);
}

fn dock_lines(app: &App, width: usize) -> Vec<Line<'static>> {
    let palette = &app.theme.palette;
    let mut lines = Vec::new();
    let width = width.max(4);
    if let Some(control) = &app.control {
        if let Some(goal) = control.goal_bar_line(app.now_ms) {
            lines.push(Line::from(Span::styled(
                truncate_chars(&goal, width),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
        }
        if let Some(loop_line) = control.loop_bar_line(app.now_ms) {
            lines.push(Line::from(Span::styled(
                truncate_chars(&loop_line, width),
                Style::default().fg(palette.accent),
            )));
        }
    }
    if !app.subagents.is_empty() {
        let active = app
            .subagents
            .iter()
            .filter(|agent| agent.is_active())
            .count();
        let total = app.subagents.len();
        let arrow = if app.agents_dock_collapsed {
            "▸"
        } else {
            "▾"
        };
        let hint = if app.agents_dock_collapsed {
            "Ctrl+R expand"
        } else {
            "Ctrl+R collapse"
        };
        lines.push(Line::from(Span::styled(
            truncate_chars(
                &format!("{arrow} {active}/{total} agents · {hint} (Enter→/agents)"),
                width,
            ),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        if !app.agents_dock_collapsed {
            let ids: Vec<String> = app.subagents.iter().map(|agent| agent.id.clone()).collect();
            let mut order: Vec<usize> = (0..app.subagents.len()).collect();
            order.sort_by_key(|index| {
                (
                    !app.subagents[*index].is_active(),
                    app.subagents[*index].depth,
                    *index,
                )
            });
            for index in order.into_iter().take(AGENTS_DOCK_MAX_ROWS) {
                let agent = &app.subagents[index];
                let short = short_agent_id(&agent.id, &ids);
                let goal = one_line_preview(&agent.goal, 34);
                let elapsed = agent
                    .elapsed_seconds(app.now_ms)
                    .map(|seconds| format!(" · {}", format_duration(seconds)))
                    .unwrap_or_default();
                let detail = one_line_preview(&agent.detail(), 24);
                let steer = if agent.accepting_steer { " ⇢" } else { "" };
                let text = truncate_chars(
                    &format!(
                        "  {} {short} {}{goal}{} · {detail}{elapsed}{steer}",
                        agent_status_glyph(&agent.status),
                        if agent.model.trim().is_empty() {
                            String::new()
                        } else {
                            format!("[{}] ", agent.model.trim())
                        },
                        if agent.tool_count > 0 {
                            format!(" · {} tools", agent.tool_count)
                        } else {
                            String::new()
                        },
                    ),
                    width,
                );
                let style = if agent.is_active() {
                    Style::default().fg(palette.system_text)
                } else {
                    Style::default().fg(palette.muted)
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
        }
    }
    if let Some(todos) = &app.todos
        && !todos.todos.is_empty()
    {
        let done = todos.done_count();
        let total = todos.todos.len();
        let pending = todos.pending_count();
        let arrow = if app.todo_collapsed { "▸" } else { "▾" };
        let mut header = format!("{arrow} Tasks ({done}/{total})");
        if pending > 0 && !todos.is_done() {
            header.push_str(&format!(
                " · {pending} pending{}",
                if todos.is_done() { " · done" } else { "" }
            ));
        }
        if !app.todo_collapsed {
            header.push_str(" · /todo collapse");
        }
        lines.push(Line::from(Span::styled(
            truncate_chars(&header, width),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        if !app.todo_collapsed {
            let tree = todos.tree();
            for (item, depth) in tree.iter().take(MAX_TODO_ROWS) {
                let indent = "  ".repeat((*depth).min(4));
                let text = truncate_chars(
                    &format!("  {indent}{} {}", item.glyph(), item.content.trim()),
                    width,
                );
                let style = match item.status.as_str() {
                    "in_progress" => Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                    "pending" => Style::default().fg(palette.system_text),
                    _ => Style::default().fg(palette.muted),
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            if tree.len() > MAX_TODO_ROWS {
                lines.push(Line::from(Span::styled(
                    truncate_chars(
                        &format!(
                            "  … {} more task{}",
                            tree.len() - MAX_TODO_ROWS,
                            if tree.len() - MAX_TODO_ROWS == 1 {
                                ""
                            } else {
                                "s"
                            }
                        ),
                        width,
                    ),
                    Style::default().fg(palette.muted),
                )));
            }
        }
    }
    let background: Vec<&crate::protocol::SessionRow> = app
        .active_sessions
        .iter()
        .filter(|row| app.session_id.as_deref() != Some(row.id.as_str()))
        .collect();
    if !background.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_chars(
                &format!(
                    "Background ({} live) · /active or /resume to switch",
                    background.len()
                ),
                width,
            ),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        for row in background.iter().take(AGENTS_DOCK_MAX_ROWS) {
            let glyph = match row.status.as_str() {
                "working" | "running" => "▶",
                "waiting" => "?",
                "starting" => "…",
                "idle" => "✓",
                _ => "·",
            };
            let title = if row.title.trim().is_empty() {
                short_id(&row.id)
            } else {
                one_line_preview(&row.title, 32)
            };
            let status = if row.status.trim().is_empty() {
                "live"
            } else {
                row.status.trim()
            };
            let model = if row.model.trim().is_empty() {
                String::new()
            } else {
                format!(" · {}", row.model.trim())
            };
            lines.push(Line::from(Span::styled(
                truncate_chars(&format!("  {glyph} {title} · {status}{model}"), width),
                Style::default().fg(palette.system_text),
            )));
        }
    }
    if !app.queued.is_empty() {
        let window = queue_window(app.queued.len(), app.queue_edit);
        let mut header = format!("Queued ({}", app.queued.len());
        header.push(')');
        if let Some(index) = app.queue_edit {
            header.push_str(&format!(
                " · editing #{} (Enter send · Esc cancel · Ctrl+X remove)",
                index + 1
            ));
        } else {
            header.push_str(" · ↑/↓ edit");
        }
        lines.push(Line::from(Span::styled(
            truncate_chars(&header, width),
            Style::default().fg(palette.muted),
        )));
        if window.show_lead {
            lines.push(Line::from(Span::styled(
                "  …",
                Style::default().fg(palette.muted),
            )));
        }
        for index in window.start..window.end {
            if let Some(item) = app.queued.get(index) {
                let active = app.queue_edit == Some(index);
                let marker = if active { "▸" } else { " " };
                let preview = one_line_preview(item, width.saturating_sub(9).max(16));
                let text = truncate_chars(&format!("{marker} {}. {preview}", index + 1), width);
                let style = if active {
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(palette.muted)
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
        }
        if window.show_tail {
            let more = app.queued.len().saturating_sub(window.end);
            lines.push(Line::from(Span::styled(
                truncate_chars(&format!("  … {more} more"), width),
                Style::default().fg(palette.muted),
            )));
        }
    }
    lines
}

fn one_line_preview(text: &str, max: usize) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&one, max.max(1))
}

fn render_transcript(frame: &mut Frame, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (lines, entry_starts) = transcript_layout(app, area.width as usize);
    let height = area.height as usize;
    let max_scroll = lines.len().saturating_sub(height);
    let (start, end) = if let Some(focus) = app
        .focused_entry
        .filter(|index| *index < entry_starts.len() && *index < app.transcript.len())
    {
        let start = entry_starts[focus].min(max_scroll);
        (start, (start + height).min(lines.len()))
    } else {
        let scroll = app.scroll_from_bottom.min(max_scroll);
        let end = lines.len().saturating_sub(scroll);
        (end.saturating_sub(height), end)
    };
    let visible: Vec<Line<'static>> = lines[start..end].to_vec();
    let paragraph = Paragraph::new(Text::from(visible));
    frame.render_widget(paragraph, area);
}

fn transcript_layout(app: &App, width: usize) -> (Vec<Line<'static>>, Vec<usize>) {
    let palette = &app.theme.palette;
    let branding = app.branding();
    let assistant_prefix = format!("{} › ", branding.response_label_or_default());
    let assistant_continuation = " ".repeat(UnicodeWidthStr::width(assistant_prefix.as_str()));
    let mut lines = Vec::new();
    let mut entry_starts = Vec::new();
    for (entry_index, entry) in app.transcript.iter().enumerate() {
        entry_starts.push(lines.len());
        match entry.role {
            Role::User => {
                push_prefixed(
                    &mut lines,
                    &entry.text,
                    "you › ",
                    "      ",
                    width,
                    Style::default()
                        .fg(palette.user)
                        .add_modifier(Modifier::BOLD),
                    Style::default(),
                );
            }
            Role::Assistant => {
                if let Some(reasoning) = app
                    .reasoning_by_entry
                    .get(&entry_index)
                    .filter(|reasoning| !reasoning.trim().is_empty())
                {
                    push_reasoning_lines(&mut lines, reasoning, width, palette, app.reasoning_full);
                }
                push_tool_lines(&mut lines, &entry.tools, width, palette);
                if !entry.text.is_empty() {
                    push_markdown_prefixed(
                        &mut lines,
                        &entry.text,
                        &assistant_prefix,
                        &assistant_continuation,
                        width,
                        Style::default()
                            .fg(palette.assistant)
                            .add_modifier(Modifier::BOLD),
                        Style::default(),
                        palette,
                    );
                }
            }
            Role::System => {
                push_prefixed(
                    &mut lines,
                    &entry.text,
                    "• ",
                    "  ",
                    width,
                    Style::default().fg(palette.system),
                    Style::default().fg(palette.system_text),
                );
            }
            Role::Tool => {
                for line in wrap_text(&entry.text, width.saturating_sub(4).max(1)) {
                    lines.push(Line::from(Span::styled(
                        format!("  ⚒ {line}"),
                        Style::default().fg(palette.tool),
                    )));
                }
            }
            Role::Error => {
                push_prefixed(
                    &mut lines,
                    &entry.text,
                    "✕ ",
                    "  ",
                    width,
                    Style::default()
                        .fg(palette.error)
                        .add_modifier(Modifier::BOLD),
                    Style::default().fg(palette.error),
                );
            }
        }
    }
    if let Some(streaming) = &app.streaming {
        push_reasoning_lines(&mut lines, &streaming.reasoning, width, palette, true);
        push_tool_lines(&mut lines, &streaming.tools, width, palette);
        if streaming.text.is_empty() && app.running {
            lines.push(Line::from(vec![
                Span::styled(
                    assistant_prefix.clone(),
                    Style::default()
                        .fg(palette.assistant)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled("…", Style::default().fg(palette.muted)),
            ]));
        } else if !streaming.text.is_empty() {
            push_markdown_prefixed(
                &mut lines,
                &streaming.text,
                &assistant_prefix,
                &assistant_continuation,
                width,
                Style::default()
                    .fg(palette.assistant)
                    .add_modifier(Modifier::BOLD),
                Style::default(),
                palette,
            );
        }
    } else if app.running {
        lines.push(Line::from(vec![
            Span::styled(
                assistant_prefix,
                Style::default()
                    .fg(palette.assistant)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("…", Style::default().fg(palette.muted)),
        ]));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("{} TUI", branding.agent_name_or_default()),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        let welcome = if branding.welcome.trim().is_empty() {
            "Send a message to start. /help shows local commands, /resume lists stored sessions."
                .to_owned()
        } else {
            branding.welcome.clone()
        };
        for line in wrap_text(&welcome, width.max(1)) {
            lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(palette.muted),
            )));
        }
    }
    (lines, entry_starts)
}

#[allow(clippy::too_many_arguments)]
fn push_markdown_prefixed(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    first_prefix: &str,
    continuation_prefix: &str,
    width: usize,
    prefix_style: Style,
    base_style: Style,
    palette: &crate::theme::Palette,
) {
    let width = width.max(1);
    let cont_width = UnicodeWidthStr::width(continuation_prefix);
    let content_width = width.saturating_sub(cont_width).max(1);
    let rendered = markdown::markdown_lines(text, content_width, palette, base_style);
    for (index, line) in rendered.into_iter().enumerate() {
        let mut spans = vec![Span::styled(
            if index == 0 {
                first_prefix.to_owned()
            } else {
                continuation_prefix.to_owned()
            },
            prefix_style,
        )];
        spans.extend(line.spans);
        lines.push(Line::from(spans));
    }
}

const REASONING_PREVIEW_LINES: usize = 10;

fn push_reasoning_lines(
    lines: &mut Vec<Line<'static>>,
    reasoning: &str,
    width: usize,
    palette: &crate::theme::Palette,
    full: bool,
) {
    let text = reasoning.trim();
    if text.is_empty() {
        return;
    }
    let style = Style::default()
        .fg(palette.muted)
        .add_modifier(Modifier::ITALIC);
    let all_lines: Vec<&str> = text.lines().collect();
    let (shown, hidden) = if full || all_lines.len() <= REASONING_PREVIEW_LINES {
        (all_lines.as_slice(), 0)
    } else {
        (
            &all_lines[..REASONING_PREVIEW_LINES],
            all_lines.len() - REASONING_PREVIEW_LINES,
        )
    };
    for (index, line) in shown.iter().enumerate() {
        let prefix = if index == 0 {
            "thinking › "
        } else {
            "           "
        };
        for wrapped in wrap_text(&format!("{prefix}{line}"), width.max(1)) {
            lines.push(Line::from(Span::styled(wrapped, style)));
        }
    }
    if hidden > 0 {
        let summary = format!("... ({hidden} more lines — /reasoning full to show)");
        for wrapped in wrap_text(&format!("           {summary}"), width.max(1)) {
            lines.push(Line::from(Span::styled(wrapped, style)));
        }
    }
}

fn push_tool_lines(
    lines: &mut Vec<Line<'static>>,
    tools: &[ToolTrace],
    width: usize,
    palette: &crate::theme::Palette,
) {
    for tool in tools {
        let glyph = match tool.status {
            ToolStatus::Running => "…",
            ToolStatus::Complete => "✓",
            ToolStatus::Blocked => "✕",
        };
        let mut text = format!("  ⚒ {} {}", glyph, tool.name);
        if let Some(detail) = tool
            .detail
            .as_deref()
            .filter(|detail| !detail.trim().is_empty())
        {
            text.push_str(" · ");
            text.push_str(&truncate_chars(detail.trim(), 80));
        }
        let style = if tool.status == ToolStatus::Blocked {
            Style::default().fg(palette.error)
        } else {
            Style::default().fg(palette.tool)
        };
        for line in wrap_text(&text, width.max(1)) {
            lines.push(Line::from(Span::styled(line, style)));
        }
    }
}

fn push_prefixed(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    first_prefix: &str,
    continuation_prefix: &str,
    width: usize,
    prefix_style: Style,
    text_style: Style,
) {
    let width = width.max(1);
    let first_width = UnicodeWidthStr::width(first_prefix);
    let cont_width = UnicodeWidthStr::width(continuation_prefix);
    let first_available = width.saturating_sub(first_width).max(1);
    let cont_available = width.saturating_sub(cont_width).max(1);
    let mut first = true;
    for logical in text.split('\n') {
        let wrapped = if first {
            wrap_text_with_width(logical, first_available)
        } else {
            wrap_text_with_width(logical, cont_available)
        };
        for piece in wrapped {
            if first {
                lines.push(Line::from(vec![
                    Span::styled(first_prefix.to_owned(), prefix_style),
                    Span::styled(piece, text_style),
                ]));
                first = false;
            } else {
                lines.push(Line::from(vec![
                    Span::styled(continuation_prefix.to_owned(), prefix_style),
                    Span::styled(piece, text_style),
                ]));
            }
        }
    }
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for logical in text.split('\n') {
        out.extend(wrap_text_with_width(logical, width.max(1)));
    }
    out
}

fn wrap_text_with_width(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let expanded = text.replace('\t', "    ");
    if expanded.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    let mut skip_escape = false;
    for ch in expanded.chars() {
        // Strip ANSI escape sequences and other control characters so gateway
        // output cannot inject terminal controls through the alternate screen.
        if skip_escape {
            if ch.is_ascii_alphabetic() || ch == '~' || ch == '\\' || ch == '\x07' {
                skip_escape = false;
            }
            continue;
        }
        if ch == '\x1b' {
            skip_escape = true;
            continue;
        }
        if ch.is_control() {
            continue;
        }
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if !current.is_empty() && char_width > 0 && current_width.saturating_add(char_width) > width
        {
            out.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(ch);
        current_width = current_width.saturating_add(char_width);
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
}

fn render_palette(frame: &mut Frame, area: Rect, app: &App, matches: &[PaletteRow]) {
    if matches.is_empty() || area.height == 0 {
        return;
    }
    let visible = area.height as usize;
    let selected = app.palette_selected.min(matches.len() - 1);
    let start = (selected + 1)
        .saturating_sub(visible)
        .min(matches.len().saturating_sub(visible));
    let mut lines = Vec::new();
    for (offset, row) in matches.iter().skip(start).take(visible).enumerate() {
        let index = start + offset;
        let marker = if index == selected { "▸ " } else { "  " };
        let text = match row {
            PaletteRow::Entry(command) => {
                let hint = if command.args_hint.is_empty() {
                    String::new()
                } else {
                    format!(" {}", command.args_hint)
                };
                let aliases = if command.aliases.is_empty() {
                    String::new()
                } else {
                    format!(
                        " ({})",
                        command
                            .aliases
                            .iter()
                            .map(|alias| format!("/{alias}"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let kind = match command.source {
                    crate::catalog::PaletteSource::Skill => "skill · ",
                    _ => "",
                };
                format!(
                    "{marker}/{}{hint}{aliases} — {kind}{}",
                    command.name, command.description
                )
            }
            PaletteRow::Item(item) => {
                let label = item.label();
                let kind = if item.is_skill() { "skill · " } else { "" };
                if item.meta.trim().is_empty() {
                    format!("{marker}{label} · {kind}completion")
                } else {
                    format!("{marker}{label} — {kind}{}", item.meta)
                }
            }
        };
        let style = if index == selected {
            Style::default()
                .fg(app.theme.palette.accent)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default().fg(app.theme.palette.system_text)
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), area);
}

fn render_input(frame: &mut Frame, area: Rect, app: &App) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let branding = app.branding();
    let prompt_prefix = format!("{} ", branding.prompt_symbol_or_default());
    let prompt_prefix_width = UnicodeWidthStr::width(prompt_prefix.as_str());
    let continuation_prefix = " ".repeat(prompt_prefix_width);
    let all_lines: Vec<&str> = app.input.split('\n').collect();
    let visible_count = area.height as usize;
    let start = all_lines.len().saturating_sub(visible_count);
    let mut lines = Vec::new();
    for (offset, line) in all_lines.iter().skip(start).enumerate() {
        let absolute = start + offset;
        let prefix = if absolute == 0 {
            prompt_prefix.clone()
        } else {
            continuation_prefix.clone()
        };
        let palette = &app.theme.palette;
        if absolute == 0 && app.input.is_empty() {
            lines.push(Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("Message {}… (/help)", branding.agent_name_or_default()),
                    Style::default().fg(palette.muted),
                ),
            ]));
        } else {
            lines.push(Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw((*line).to_owned()),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), area);

    // Place the terminal cursor on the composer position when visible.
    let before: String = app.input.chars().take(app.cursor).collect();
    let cursor_line = before.matches('\n').count();
    let line_start = before.rfind('\n').map_or(0, |index| index + 1);
    let column_text = &before[line_start..];
    let column = prompt_prefix_width + UnicodeWidthStr::width(column_text);
    if cursor_line >= start {
        let row = area.y + (cursor_line - start) as u16;
        let col = area.x + (column as u16).min(area.width.saturating_sub(1));
        if row < area.y + area.height {
            frame.set_cursor_position((col, row));
        }
    }
}

fn render_prompt(frame: &mut Frame, area: Rect, title: String, lines: Vec<Line<'static>>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let color = title_color(&title);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(color))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, area);
}

fn title_color(title: &str) -> Color {
    if title.starts_with("Approval") {
        Color::Yellow
    } else if title.starts_with("Clarify") {
        Color::Cyan
    } else if title.starts_with("sudo") || title.starts_with("secret") || title.starts_with("MCP") {
        Color::Magenta
    } else {
        Color::Blue
    }
}

fn prompt_content(prompt: &PendingPrompt, width: usize) -> (String, Vec<Line<'static>>) {
    match &prompt.kind {
        PromptKind::Approval(approval) => {
            let mut lines = Vec::new();
            let header = if approval.prompt.description.trim().is_empty() {
                match approval.prompt.kind.as_str() {
                    "access" => "Folder access request".to_owned(),
                    "network" => "Network access request".to_owned(),
                    _ => "Dangerous command".to_owned(),
                }
            } else {
                approval.prompt.description.clone()
            };
            for line in wrap_text(&header, width.max(1)) {
                lines.push(Line::from(Span::styled(
                    line,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            if approval.prompt.smart_denied {
                for line in wrap_text(
                    "Smart approval blocked this command — override once or deny; tell Hermes what to do instead.",
                    width.max(1),
                ) {
                    lines.push(Line::from(Span::styled(
                        line,
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
            let mut meta = Vec::new();
            if !approval.prompt.kind.trim().is_empty() && approval.prompt.kind != "command" {
                meta.push(format!("kind: {}", approval.prompt.kind.trim()));
            }
            if let Some(path) = approval
                .prompt
                .path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
            {
                meta.push(format!("path: {}", path.trim()));
            }
            if let Some(host) = approval
                .prompt
                .host
                .as_deref()
                .filter(|host| !host.trim().is_empty())
            {
                meta.push(format!("host: {}", host.trim()));
            }
            if let Some(risk) = approval
                .prompt
                .risk
                .as_deref()
                .filter(|risk| !risk.trim().is_empty())
            {
                meta.push(format!("risk: {}", risk.trim()));
            }
            if !meta.is_empty() {
                for line in wrap_text(&format!("  {}", meta.join(" · ")), width.max(1)) {
                    lines.push(Line::from(Span::styled(
                        line,
                        Style::default().fg(Color::Gray),
                    )));
                }
            }
            let detail = approval.prompt.display_detail();
            if !detail.trim().is_empty() && detail != header {
                let wrapped: Vec<String> = wrap_text(&detail, width.saturating_sub(2).max(1))
                    .into_iter()
                    .map(|line| format!("  {line}"))
                    .collect();
                let total = wrapped.len();
                let (start, end, pages) =
                    command_page(total, approval.page, APPROVAL_COMMAND_PAGE_LINES);
                for line in &wrapped[start..end] {
                    lines.push(Line::from(Span::raw(line.clone())));
                }
                if pages > 1 {
                    let page_number = (approval.page % pages) + 1;
                    let pager = if end < total {
                        format!(
                            "lines {}–{} of {total} · page {page_number}/{pages} · press v to see the rest before choosing (PgUp/PgDn page)",
                            start + 1,
                            end
                        )
                    } else {
                        format!(
                            "lines {}–{} of {total} (end) · page {page_number}/{pages} · press v to see the start",
                            start + 1,
                            end
                        )
                    };
                    lines.push(Line::from(Span::styled(
                        pager,
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
            if let Some(tool) = approval
                .prompt
                .tool_name
                .as_deref()
                .filter(|tool| !tool.trim().is_empty())
            {
                lines.push(Line::from(Span::styled(
                    format!("  tool: {tool}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(""));
            let rows = approval.rows();
            for (index, choice) in rows.iter().enumerate() {
                let marker = if index == approval.selected {
                    "▸ "
                } else {
                    "  "
                };
                let label = if choice == "tell" {
                    "No, and tell Hermes what to do instead".to_owned()
                } else {
                    crate::protocol::ApprovalPrompt::choice_label(choice).to_owned()
                };
                let text = format!("{marker}{}. {label}", index + 1);
                let style = if index == approval.selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(text, style)));
            }
            if approval.telling {
                lines.push(Line::from(vec![
                    Span::styled("> ", Style::default().fg(Color::Cyan)),
                    Span::raw(format!("{}▌", approval.instruction)),
                ]));
            } else if approval.tell_in_flight {
                lines.push(Line::from(Span::styled(
                    "Sending instruction… (denial follows)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            ("Approval".to_owned(), lines)
        }
        PromptKind::Clarify(clarify) => clarify_content(clarify, width),
        PromptKind::McpInteractive(ui) => {
            let mut lines = Vec::new();
            let title = ui.title();
            for line in ui.body_lines() {
                for wrapped in wrap_text(&line, width.max(1)) {
                    lines.push(Line::from(Span::raw(wrapped)));
                }
            }
            if ui.accept_result().is_some() {
                lines.push(Line::from(Span::styled(
                    "Enter/a accept · d/Esc decline · c cancel",
                    Style::default().fg(Color::DarkGray),
                )));
            } else if ui.decline_result().is_some() {
                lines.push(Line::from(Span::styled(
                    "d/Esc decline · c cancel",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "c cancel",
                    Style::default().fg(Color::DarkGray),
                )));
            }
            (title, lines)
        }
        PromptKind::Value(value_prompt) => {
            let mut lines = Vec::new();
            for line in wrap_text(&value_prompt.prompt.label, width.max(1)) {
                lines.push(Line::from(Span::styled(
                    line,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
            }
            if let Some(detail) = value_prompt
                .prompt
                .detail
                .as_deref()
                .filter(|detail| !detail.trim().is_empty())
            {
                for line in wrap_text(detail, width.saturating_sub(2).max(1)) {
                    lines.push(Line::from(Span::styled(
                        format!("  {line}"),
                        Style::default().fg(Color::Gray),
                    )));
                }
            }
            let shown = if value_prompt.prompt.masked {
                "•".repeat(value_prompt.buffer.chars().count())
            } else {
                value_prompt.buffer.clone()
            };
            lines.push(Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::Cyan)),
                Span::raw(shown),
            ]));
            let title = match value_prompt.prompt.method.as_str() {
                "sudo" => "sudo password".to_owned(),
                "secret" => "secret value".to_owned(),
                "vault.unlock_prompt" => "vault unlock".to_owned(),
                "vault.save_login" => "vault save login".to_owned(),
                "vault.code" => "verification code".to_owned(),
                other => other.to_owned(),
            };
            (title, lines)
        }
    }
}

fn command_page(total: usize, page: usize, size: usize) -> (usize, usize, usize) {
    let size = size.max(1);
    let pages = total.div_ceil(size).max(1);
    let start = (page % pages) * size;
    (start, total.min(start + size), pages)
}

fn clarify_content(clarify: &ClarifyUi, width: usize) -> (String, Vec<Line<'static>>) {
    use crate::protocol::ClarifyPrompt;
    let mut lines = Vec::new();
    let total = clarify.prompt.questions.len();
    let title = format!("Clarify {}/{}", clarify.active + 1, total.max(1));
    if clarify.prompt.questions.is_empty() {
        lines.push(Line::from("No questions."));
        return (title, lines);
    }
    let answered = clarify
        .prompt
        .questions
        .iter()
        .filter(|question| clarify.answers.contains_key(&question.qid))
        .count();
    lines.push(Line::from(Span::styled(
        format!(
            "ask · {total} question{} · {answered}/{total} answered",
            if total == 1 { "" } else { "s" }
        ),
        Style::default().fg(Color::Gray),
    )));
    for (index, question) in clarify.prompt.questions.iter().enumerate() {
        let is_active = index == clarify.active;
        let answer = clarify.answers.get(&question.qid);
        let marker = if answer.is_some() {
            "✓"
        } else if is_active {
            "▸"
        } else {
            "·"
        };
        let question_style = if is_active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if answer.is_some() {
            Style::default().fg(Color::Green)
        } else {
            Style::default().fg(Color::Gray)
        };
        for line in wrap_text(&format!("{marker} {}", question.question), width.max(1)) {
            lines.push(Line::from(Span::styled(line, question_style)));
        }
        if let Some(answer) = answer {
            let rendered = ClarifyPrompt::answer_text(question, Some(answer));
            let style = if rendered == "(skipped)" {
                Style::default().fg(Color::DarkGray)
            } else {
                Style::default().fg(Color::Green)
            };
            for line in wrap_text(&format!("    {rendered}"), width.max(1)) {
                lines.push(Line::from(Span::styled(line, style)));
            }
        }
        if !is_active {
            continue;
        }
        if clarify.typing || question.choices.is_empty() {
            if clarify.typing {
                let shown = if clarify.custom.is_empty() {
                    "▌".to_owned()
                } else {
                    format!("{}▌", clarify.custom)
                };
                lines.push(Line::from(vec![
                    Span::styled("  > ", Style::default().fg(Color::Cyan)),
                    Span::raw(truncate_chars(&shown, width.saturating_sub(4).max(1))),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    "  Type your answer:",
                    Style::default().fg(Color::Gray),
                )));
            }
        } else {
            for (choice_index, choice) in question.choices.iter().enumerate() {
                let selected = clarify.selected == choice_index;
                let marker = if selected { "▸ " } else { "  " };
                let picked = if question.multi_select {
                    if clarify.picked.iter().any(|picked| picked == choice) {
                        "[x] "
                    } else {
                        "[ ] "
                    }
                } else if answer.is_some_and(|answer| answer == choice) {
                    "✓ "
                } else {
                    ""
                };
                let text = format!("  {marker}{}. {picked}{choice}", choice_index + 1);
                let style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    truncate_chars(&text, width.max(1)),
                    style,
                )));
            }
            let other_selected = clarify.selected >= question.choices.len();
            let marker = if other_selected { "▸ " } else { "  " };
            let style = if other_selected {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                truncate_chars(
                    &format!(
                        "  {marker}{}. Other… (type answer)",
                        question.choices.len() + 1
                    ),
                    width.max(1),
                ),
                style,
            )));
            if question.multi_select && !clarify.picked.is_empty() {
                lines.push(Line::from(Span::styled(
                    truncate_chars(
                        &format!("  selected: {}", clarify.picked.join(", ")),
                        width.max(1),
                    ),
                    Style::default().fg(Color::Green),
                )));
            }
        }
    }
    let answered = clarify
        .prompt
        .questions
        .iter()
        .filter(|question| clarify.answers.contains_key(&question.qid))
        .count();
    lines.push(Line::from(Span::styled(
        format!(
            "answered {answered}/{total} · Tab/Shift+Tab switches question · Esc cancel{}",
            if clarify.lock_in_flight {
                " · saving…"
            } else {
                ""
            }
        ),
        Style::default().fg(Color::DarkGray),
    )));
    (title, lines)
}

fn render_transcript_search(
    frame: &mut Frame,
    area: Rect,
    search: &TranscriptSearchState,
    app: &App,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let palette = &app.theme.palette;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(Span::styled(
            " Transcript Search ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        truncate_chars(
            &format!(
                "Search: {}▌  ({} match{})",
                search.query,
                search.matches.len(),
                if search.matches.len() == 1 { "" } else { "es" }
            ),
            inner_width,
        ),
        Style::default()
            .fg(palette.accent)
            .add_modifier(Modifier::BOLD),
    )));
    let available = inner_height.saturating_sub(2).max(1);
    if search.matches.is_empty() {
        lines.push(Line::from(Span::styled(
            "No matches. Type to search, Backspace edits, Esc closes.",
            Style::default().fg(palette.muted),
        )));
    } else {
        let selected = search.selected.min(search.matches.len().saturating_sub(1));
        let start = (selected + 1)
            .saturating_sub(available)
            .min(search.matches.len().saturating_sub(available));
        for (offset, entry_index) in search
            .matches
            .iter()
            .enumerate()
            .skip(start)
            .take(available)
        {
            let Some((role, text)) = app.search_match_content(*entry_index) else {
                continue;
            };
            let marker = if offset == selected { "▸ " } else { "  " };
            let role = match role {
                Role::User => "you",
                Role::Assistant => "hermes",
                Role::System => "sys",
                Role::Tool => "tool",
                Role::Error => "err",
            };
            let preview = truncate_chars(
                &text.split_whitespace().collect::<Vec<_>>().join(" "),
                inner_width.saturating_sub(14),
            );
            let text = format!("{marker}{}. [{role}] {preview}", offset + 1);
            let style = if offset == selected {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default().fg(palette.system_text)
            };
            lines.push(Line::from(Span::styled(text, style)));
        }
    }
    frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
}

fn render_help_panel(frame: &mut Frame, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let palette = &app.theme.palette;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(Span::styled(
            " Help & Keys ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let mut lines = Vec::new();
    for raw in app.help_text().lines() {
        for wrapped in wrap_text(raw, inner_width) {
            if lines.len() < inner_height {
                let style = if raw.ends_with(":") || raw.starts_with("Local commands") {
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(palette.system_text)
                };
                lines.push(Line::from(Span::styled(wrapped, style)));
            }
        }
    }
    frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
}

fn render_picker(frame: &mut Frame, area: Rect, picker: &SessionPickerState, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let palette = &app.theme.palette;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(Span::styled(
            " Sessions ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let mut lines = Vec::new();
    let visible_total = picker.visible_count();
    let mut header = if picker.search_mode {
        format!("Search: {}▌", picker.query)
    } else if !picker.query.trim().is_empty() {
        format!("Filter: {}", picker.query)
    } else if picker.include_archived && picker.include_hidden {
        "Showing archived and hidden sessions".to_owned()
    } else if picker.include_archived {
        "Showing archived sessions too".to_owned()
    } else if picker.include_hidden {
        "Showing hidden sessions too".to_owned()
    } else {
        format!("{visible_total} session(s)")
    };
    if picker.group_lineage {
        header.push_str(" · lineage grouped");
    }
    if !picker.marked.is_empty() {
        header.push_str(&format!(" · {} marked", picker.marked.len()));
    }
    lines.push(Line::from(Span::styled(
        truncate_chars(&header, inner_width),
        Style::default().fg(palette.muted),
    )));
    if let PickerEditor::Rename { input } = &picker.editor {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!("Rename: {input}▌"), inner_width),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(status) = picker.status.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_chars(status, inner_width),
            Style::default().fg(palette.system),
        )));
    }
    let used_header = lines.len();
    let available = inner_height.saturating_sub(used_header).max(1);
    if picker.rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No stored sessions. Press n for a new session, Esc to cancel.",
            Style::default().fg(Color::Gray),
        )));
    } else if visible_total == 0 {
        lines.push(Line::from(Span::styled(
            "No matching sessions. Backspace search, o archived, h hidden, g group, Esc cancel.",
            Style::default().fg(Color::Gray),
        )));
    } else {
        let selected = picker.selected.min(visible_total.saturating_sub(1));
        let (start, end) = picker_window(visible_total, selected, available);
        for slot in start..end {
            let Some(row_index) = picker.visible_at(slot) else {
                continue;
            };
            let row = &picker.rows[row_index];
            let title = if row.title.trim().is_empty() {
                "(untitled)".to_owned()
            } else {
                row.title.clone()
            };
            let preview = truncate_chars(row.preview.trim(), 48);
            let mark = if picker.marked.contains(&row.id) {
                "[x] "
            } else {
                "[ ] "
            };
            let pinned = if row.pinned { "★ " } else { "" };
            let archived = if row.archived { " (archived)" } else { "" };
            let live = if row.live {
                match row.status.as_str() {
                    "working" | "running" => " ▶ live",
                    "waiting" => " ? live",
                    "idle" => " ✓ live",
                    _ => " · live",
                }
            } else {
                ""
            };
            let lineage = if picker.group_lineage && row.parent_id.is_some() {
                "↳ "
            } else {
                ""
            };
            let child = if picker.include_hidden && row.hidden {
                " (hidden)"
            } else {
                ""
            };
            let mut text = format!(
                "{mark}{}. {pinned}{lineage}{title}{archived}{live}{child} · {} msgs · {}",
                slot + 1,
                row.message_count,
                short_id(&row.id)
            );
            if !preview.is_empty() {
                text.push_str(" · ");
                text.push_str(&preview);
            }
            let text = truncate_chars(&text, inner_width);
            let style = if slot == selected {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else if row.archived {
                Style::default().fg(palette.muted)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(text, style)));
        }
    }
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, area);
}

fn render_agents_panel(frame: &mut Frame, area: Rect, panel: &AgentsPanelState, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let palette = &app.theme.palette;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(Span::styled(
            " Agents ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let active = app
        .subagents
        .iter()
        .filter(|agent| agent.is_active())
        .count();
    lines.push(Line::from(Span::styled(
        truncate_chars(
            &format!(
                "Subagents: {active} active · {} total · Enter/t tail · s steer · x interrupt · X all · r refresh · Esc close",
                app.subagents.len()
            ),
            inner_width,
        ),
        Style::default().fg(palette.muted),
    )));
    if let Some(status) = panel.status.as_deref() {
        lines.push(Line::from(Span::styled(
            truncate_chars(status, inner_width),
            Style::default().fg(palette.system),
        )));
    }
    if let Some(steer) = panel.steer.as_ref() {
        lines.push(Line::from(Span::styled(
            truncate_chars(&format!("Steer agent {}:", steer.subagent_id), inner_width),
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            truncate_chars(
                "Instruction is queued into the live child; Esc cancels.",
                inner_width,
            ),
            Style::default().fg(palette.muted),
        )));
        let suffix = if steer.in_flight {
            " (sending…)"
        } else {
            "▌"
        };
        lines.push(Line::from(vec![
            Span::styled("› ", Style::default().fg(palette.accent)),
            Span::raw(truncate_chars(
                &format!("{}{}", steer.input, suffix),
                inner_width.saturating_sub(2),
            )),
        ]));
        let paragraph = Paragraph::new(Text::from(lines)).block(block);
        frame.render_widget(paragraph, area);
        return;
    }
    if let Some(tail) = panel.tail.as_ref() {
        render_agent_tail(&mut lines, tail, inner_width, inner_height);
        let paragraph = Paragraph::new(Text::from(lines)).block(block);
        frame.render_widget(paragraph, area);
        return;
    }
    if app.subagents.is_empty() {
        lines.push(Line::from(Span::styled(
            "No subagents in this session. Press r to refresh, Esc to close.",
            Style::default().fg(Color::Gray),
        )));
    } else {
        let ids: Vec<String> = app.subagents.iter().map(|agent| agent.id.clone()).collect();
        let available = inner_height.saturating_sub(lines.len()).max(1);
        let selected = panel.selected.min(app.subagents.len().saturating_sub(1));
        let per_row = 2usize;
        let visible_rows = (available / per_row).max(1);
        let start = (selected + 1)
            .saturating_sub(visible_rows)
            .min(app.subagents.len().saturating_sub(visible_rows));
        for (offset, agent) in app
            .subagents
            .iter()
            .enumerate()
            .skip(start)
            .take(visible_rows)
        {
            let short = short_agent_id(&agent.id, &ids);
            let marker = if offset == selected { "▸ " } else { "  " };
            let steer = if agent.accepting_steer {
                " · steerable"
            } else {
                ""
            };
            let model = if agent.model.trim().is_empty() {
                String::new()
            } else {
                format!(" · {}", agent.model.trim())
            };
            let elapsed = agent
                .elapsed_seconds(app.now_ms)
                .map(|seconds| format!(" · {}", format_duration(seconds)))
                .unwrap_or_default();
            let tools = if agent.tool_count > 0 {
                format!(" · {} tools", agent.tool_count)
            } else {
                String::new()
            };
            let title = format!(
                "{marker}{} {short} · {} · {}{model}{elapsed}{tools}{steer}",
                agent_status_glyph(&agent.status),
                if agent.goal.trim().is_empty() {
                    "agent"
                } else {
                    agent.goal.trim()
                },
                agent.status
            );
            let style = if offset == selected {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else if agent.is_active() {
                Style::default().fg(palette.system_text)
            } else {
                Style::default().fg(palette.muted)
            };
            lines.push(Line::from(Span::styled(
                truncate_chars(&title, inner_width),
                style,
            )));
            let detail = format!(
                "    ↳ {}{}",
                one_line_preview(&agent.detail(), inner_width.saturating_sub(12)),
                agent
                    .child_session_id
                    .as_deref()
                    .map(|child| format!(" · child {}", short_id(child)))
                    .unwrap_or_default()
            );
            lines.push(Line::from(Span::styled(
                truncate_chars(&detail, inner_width),
                Style::default().fg(palette.muted),
            )));
        }
    }
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, area);
}

fn render_agent_tail(
    lines: &mut Vec<Line<'static>>,
    tail: &SubagentTailView,
    width: usize,
    height: usize,
) {
    lines.push(Line::from(Span::styled(
        truncate_chars(
            &format!(
                "Transcript · {} · Esc/Enter back · PgUp/PgDn scroll · r refresh",
                tail.subagent_id
            ),
            width,
        ),
        Style::default().fg(Color::Cyan),
    )));
    if tail.loading {
        lines.push(Line::from(Span::styled(
            "Loading transcript…",
            Style::default().fg(Color::DarkGray),
        )));
        return;
    }
    if !tail.available {
        lines.push(Line::from(Span::styled(
            if tail.text.trim().is_empty() {
                "Transcript unavailable.".to_owned()
            } else {
                truncate_chars(&tail.text, width)
            },
            Style::default().fg(Color::Yellow),
        )));
        return;
    }
    let mut text_lines = Vec::new();
    if tail.truncated {
        text_lines.push(Line::from(Span::styled(
            "… earlier output truncated …",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for raw in tail.text.lines() {
        for wrapped in wrap_text(raw, width.max(1)) {
            text_lines.push(Line::from(Span::raw(wrapped)));
        }
    }
    let available = height.saturating_sub(lines.len()).max(1);
    let end = text_lines.len().saturating_sub(tail.scroll);
    let start = end.saturating_sub(available);
    lines.extend(
        text_lines
            .into_iter()
            .skip(start)
            .take(end.saturating_sub(start)),
    );
}

fn render_model_picker(frame: &mut Frame, area: Rect, picker: &ModelPickerState, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let palette = &app.theme.palette;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(palette.accent))
        .title(Span::styled(
            " Models ",
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let inner_height = area.height.saturating_sub(2).max(1) as usize;
    let mut lines = Vec::new();
    let header = if picker.current_model.is_empty() {
        "current: (not set)".to_owned()
    } else if picker.current_provider.is_empty() {
        format!("current: {}", picker.current_model)
    } else {
        format!(
            "current: {} ({})",
            picker.current_model, picker.current_provider
        )
    };
    lines.push(Line::from(Span::styled(
        truncate_chars(&header, inner_width),
        Style::default().fg(palette.muted),
    )));
    let available = inner_height.saturating_sub(1).max(1);
    if picker.rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No configured models. Esc to cancel.",
            Style::default().fg(palette.system_text),
        )));
    } else {
        let selected = picker.selected.min(picker.rows.len() - 1);
        let start = (selected + 1)
            .saturating_sub(available)
            .min(picker.rows.len().saturating_sub(available));
        for (offset, row) in picker.rows.iter().enumerate().skip(start).take(available) {
            let marker = if offset == selected { "▸ " } else { "  " };
            let current = if row.is_current { " · current" } else { "" };
            let auth = if row.authenticated {
                ""
            } else {
                " · needs key"
            };
            let text = truncate_chars(
                &format!(
                    "{marker}{} · {}{current}{auth}",
                    row.model, row.provider_label
                ),
                inner_width,
            );
            let style = if offset == selected {
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(text, style)));
        }
    }
    let paragraph = Paragraph::new(Text::from(lines)).block(block);
    frame.render_widget(paragraph, area);
}

enum FooterMode<'a> {
    Chat,
    Picker,
    Panel,
    Prompt(&'a PendingPrompt),
}

fn context_footer_span(app: &App) -> Option<(String, Color)> {
    let context = app.context.as_ref()?;
    if !context.present {
        return None;
    }
    let percent = context.percent_or_computed();
    let estimated = if context.estimated { "~" } else { "" };
    let text = if context.max > 0 {
        let percent = percent.unwrap_or(0.0);
        let bar = context_bar(percent, 6);
        format!(
            "[{bar}] {estimated}{percent:.0}% · {estimated}{}/{}",
            compact_number(context.used),
            compact_number(context.max)
        )
    } else if context.total > 0 {
        format!("{estimated}{} tok", compact_number(context.total))
    } else {
        return None;
    };
    let color = match percent {
        Some(value) if value >= 95.0 => Color::Red,
        Some(value) if value > 80.0 => Color::Yellow,
        Some(value) if value >= 50.0 => Color::Yellow,
        _ => Color::Green,
    };
    Some((text, color))
}

fn push_pause_footer_spans(app: &App, spans: &mut Vec<Span<'static>>) {
    if !app.running
        && let Some(ended_at) = app.last_turn_ended_ms
    {
        let elapsed = app.now_ms.saturating_sub(ended_at) as f64 / 1000.0;
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            format!("✓ {}", format_duration(elapsed)),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if let Some((label, live)) = prompt_cache_status(app.prompt_cache_warm_until, app.now_ms) {
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            label,
            Style::default().fg(if live { Color::Green } else { Color::Yellow }),
        ));
    }
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App, mode: FooterMode<'_>) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let (conn_glyph, conn_label, conn_color) = match &app.connection {
        ConnectionState::Connecting => ("◌", "connecting".to_owned(), Color::Cyan),
        ConnectionState::Connected => ("●", "connected".to_owned(), Color::Green),
        ConnectionState::Reconnecting { attempt } => (
            "◌",
            format!("reconnecting {attempt}/{}", RECOVERY_LIMIT_LABEL),
            Color::Yellow,
        ),
        ConnectionState::Disconnected { .. } => ("○", "disconnected".to_owned(), Color::Red),
    };
    let mut spans = Vec::new();
    let activity = activity_indicator_for(
        app.indicator_style,
        app.now_ms,
        app.turn_started_ms,
        app.running,
    );
    if matches!(app.status_bar, StatusBarMode::Full) {
        spans.push(Span::styled(
            format!("{conn_glyph} {conn_label}"),
            Style::default().fg(conn_color).add_modifier(Modifier::BOLD),
        ));
        if app.battery_enabled
            && let Some(info) = app.battery.as_ref().filter(|info| info.available)
        {
            let color = match info.category.as_str() {
                "good" => Color::Green,
                "warn" => Color::Yellow,
                "bad" => Color::Red,
                "critical" => Color::Red,
                _ => Color::DarkGray,
            };
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                battery_label(info.percent, info.plugged),
                Style::default().fg(color),
            ));
        }
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        let session_label = app
            .session_title()
            .map(str::to_owned)
            .or_else(|| app.session_id.as_deref().map(short_id))
            .unwrap_or_else(|| "no session".to_owned());
        spans.push(Span::styled(
            session_label,
            Style::default().add_modifier(Modifier::BOLD),
        ));
        if !app.session_info.model.is_empty() {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            let model = if app.session_info.provider.is_empty() {
                app.session_info.model.clone()
            } else {
                format!("{} ({})", app.session_info.model, app.session_info.provider)
            };
            spans.push(Span::raw(model));
        }
        if let Some(branch) = app
            .git_branch
            .as_deref()
            .filter(|branch| !branch.trim().is_empty())
        {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("⎇ {}", truncate_chars(branch.trim(), 28)),
                Style::default().fg(Color::Gray),
            ));
        }
        if app.session_info.mcp_connected > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} MCP", app.session_info.mcp_connected),
                Style::default().fg(Color::Cyan),
            ));
        }
        if !app.session_info.version.trim().is_empty() {
            let mut badge = format!(" v{}", app.session_info.version.trim());
            if let Some(behind) = app.session_info.update_behind.filter(|behind| *behind > 0) {
                badge.push_str(&format!(" ↑{behind}"));
            }
            spans.push(Span::styled(badge, Style::default().fg(Color::DarkGray)));
        } else if !app.session_info.release_date.trim().is_empty() {
            spans.push(Span::styled(
                format!(" {}", app.session_info.release_date.trim()),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if app.active_sessions.len() > 1 {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} live", app.active_sessions.len()),
                Style::default().fg(Color::Cyan),
            ));
        }
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            activity,
            Style::default().fg(if app.running {
                Color::Yellow
            } else {
                Color::Green
            }),
        ));
        if let Some((context, color)) = context_footer_span(app) {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(context, Style::default().fg(color)));
        }
        push_pause_footer_spans(app, &mut spans);
        if let Some(control) = &app.control {
            if let Some(goal) = control.goal_line() {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(goal, Style::default().fg(Color::Yellow)));
            }
            if let Some(loop_line) = control.loop_line() {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                spans.push(Span::styled(loop_line, Style::default().fg(Color::Cyan)));
            }
        }
        if !app.subagents.is_empty() {
            let active = app
                .subagents
                .iter()
                .filter(|agent| agent.is_active())
                .count();
            let total = app.subagents.len();
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{active}/{total} agents"),
                Style::default().fg(if active > 0 { Color::Cyan } else { Color::Gray }),
            ));
        }
        if !app.queued.is_empty() {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} queued", app.queued.len()),
                Style::default().fg(Color::Yellow),
            ));
        }
        if let Some(usage) = &app.usage {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} tok", usage.total),
                Style::default().fg(Color::Gray),
            ));
        }
    } else if matches!(app.status_bar, StatusBarMode::Compact) {
        spans.push(Span::styled(
            format!("{conn_glyph} {conn_label}"),
            Style::default().fg(conn_color).add_modifier(Modifier::BOLD),
        ));
        if app.battery_enabled
            && let Some(info) = app.battery.as_ref().filter(|info| info.available)
        {
            let color = match info.category.as_str() {
                "good" => Color::Green,
                "warn" => Color::Yellow,
                "bad" | "critical" => Color::Red,
                _ => Color::DarkGray,
            };
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                battery_label(info.percent, info.plugged),
                Style::default().fg(color),
            ));
        }
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            activity,
            Style::default().fg(if app.running {
                Color::Yellow
            } else {
                Color::Green
            }),
        ));
        if !app.session_info.model.is_empty() {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::raw(app.session_info.model.clone()));
        }
        if let Some(branch) = app
            .git_branch
            .as_deref()
            .filter(|branch| !branch.trim().is_empty())
        {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("⎇ {}", truncate_chars(branch.trim(), 20)),
                Style::default().fg(Color::Gray),
            ));
        }
        if let Some((context, color)) = context_footer_span(app) {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(context, Style::default().fg(color)));
        }
        push_pause_footer_spans(app, &mut spans);
        if !app.queued.is_empty() {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} queued", app.queued.len()),
                Style::default().fg(Color::Yellow),
            ));
        }
        if let Some(usage) = &app.usage {
            spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(
                format!("{} tok", usage.total),
                Style::default().fg(Color::Gray),
            ));
        }
    }
    let line1 = Line::from(spans);
    let line2 = if matches!(mode, FooterMode::Chat) && app.notice.is_some() {
        let notice = app.notice.as_deref().unwrap_or_default();
        Line::from(Span::styled(
            format!("› {notice}"),
            Style::default().fg(Color::Yellow),
        ))
    } else {
        let hints = match mode {
            FooterMode::Picker => {
                "↑/↓ select · Enter resume/switch · 1-9 quick pick · / search · Space mark · r rename · a/u archive · H hide · h hidden · g group · c/Ctrl+D close live · d delete · e export · o archived · n new · Esc cancel".to_owned()
            }
            FooterMode::Panel => match &app.panel {
                Some(PanelState::ModelPicker(_)) => {
                    "↑/↓ select model · Enter apply · Esc cancel".to_owned()
                }
                Some(PanelState::TranscriptSearch(_)) => {
                    "type to filter · ↑/↓ match · Enter jump · Esc close".to_owned()
                }
                Some(PanelState::Agents(_)) => {
                    "↑/↓ select · Enter tail · s steer · x interrupt · X interrupt all · r refresh · Esc close".to_owned()
                }
                Some(PanelState::Help) => "Esc close".to_owned(),
                None => String::new(),
            },
            FooterMode::Prompt(prompt) => match &prompt.kind {
                PromptKind::Approval(approval) => {
                    if approval.telling {
                        "type instruction · Enter steer + deny · Esc back".to_owned()
                    } else {
                        "↑/↓ select · Enter confirm · 1-N or o/s/a/d quick pick · v/PgDn/PgUp page · t tell · Esc deny"
                            .to_owned()
                    }
                }
                PromptKind::Clarify(clarify) => {
                    if clarify.lock_in_flight {
                        "saving answer…".to_owned()
                    } else if clarify.typing {
                        "Enter lock answer · Esc back to choices".to_owned()
                    } else {
                        "↑/↓ select · Space toggles multi-select · Tab/Shift+Tab question · Enter confirm · Esc cancel"
                            .to_owned()
                    }
                }
                PromptKind::Value(_) => {
                    "Enter submit/save · Esc/Ctrl+C decline".to_owned()
                }
                PromptKind::McpInteractive(ui) => {
                    if ui.accept_result().is_some() {
                        "Enter/a accept · d/Esc decline · c cancel".to_owned()
                    } else if ui.decline_result().is_some() {
                        "d/Esc decline · c cancel".to_owned()
                    } else {
                        "c cancel".to_owned()
                    }
                }
            },
            FooterMode::Chat => {
                if !app.palette_rows().is_empty() {
                    "Tab/↑/↓ complete · Enter run · / commands".to_owned()
                } else if app.queue_edit.is_some() {
                    "Enter send edited queued message · Esc cancel · Ctrl+X remove".to_owned()
                } else if app.paste_span.is_some() {
                    "Ctrl+P collapse paste · Enter send".to_owned()
                } else {
                    "Enter send · Shift+Enter newline · / commands · Ctrl+F search · Ctrl+C interrupt/clear/exit"
                        .to_owned()
                }
            }
        };
        Line::from(Span::styled(hints, Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(Text::from(vec![line1, line2])), area);
}

const RECOVERY_LIMIT_LABEL: usize = crate::app::RECOVERY_LIMIT;

/// Convenience for tests and embedders: render into a fresh `TestBackend` and
/// return the visible text rows separated by newlines.
pub fn render_app_to_string(app: &App, width: u16, height: u16) -> String {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| render_app(frame, app))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        let mut row = String::new();
        for x in 0..width {
            if let Some(cell) = buffer.cell((x, y)) {
                let symbol = cell.symbol();
                if symbol.is_empty() {
                    row.push(' ');
                } else {
                    row.push_str(symbol);
                }
            }
        }
        out.push_str(row.trim_end());
        out.push('\n');
    }
    out
}
