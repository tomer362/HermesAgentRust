//! PDF page layout reconstruction: groups positioned text/image runs into
//! visual lines, inserts spacing from horizontal gaps, and reconstructs
//! aligned multi-column blocks as Markdown tables.

const MAX_LAYOUT_RUNS: usize = 200_000;
const MAX_TABLE_COLUMNS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunKind {
    Text,
    Placeholder,
}

#[derive(Clone, Debug)]
pub(super) struct PositionedRun {
    pub x: f64,
    pub y: f64,
    pub font_size: f64,
    pub text: String,
    pub kind: RunKind,
    pub order: usize,
    pub newline_before: bool,
}

pub(super) struct LayoutResult {
    pub text: String,
    pub text_chars: usize,
    pub tables: usize,
    pub truncated: bool,
}

pub(super) fn approximate_width(text: &str, font_size: f64) -> f64 {
    let font_size = if font_size.is_finite() {
        font_size.clamp(0.5, 400.0)
    } else {
        12.0
    };
    let mut units = 0.0f64;
    for character in text.chars() {
        units += match character {
            '\u{0300}'..='\u{036f}' => 0.0,
            ' ' | '\t' => 0.25,
            '\u{1100}'..='\u{115f}'
            | '\u{2e80}'..='\u{a4cf}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{f900}'..='\u{faff}'
            | '\u{fe10}'..='\u{fe6f}'
            | '\u{ff00}'..='\u{ffef}' => 1.0,
            _ => 0.5,
        };
    }
    units * font_size
}

struct Run {
    x: f64,
    y: f64,
    font_size: f64,
    text: String,
    kind: RunKind,
    order: usize,
    newline_before: bool,
}

struct Cell {
    x: f64,
    last_end: f64,
    text: String,
}

struct Line {
    y: f64,
    min_order: usize,
    runs: Vec<Run>,
}

fn sanitize(mut runs: Vec<PositionedRun>) -> (Vec<Run>, bool) {
    let truncated = runs.len() > MAX_LAYOUT_RUNS;
    if truncated {
        runs.truncate(MAX_LAYOUT_RUNS);
    }
    let sanitized = runs
        .into_iter()
        .filter(|run| !run.text.is_empty())
        .map(|run| Run {
            x: if run.x.is_finite() { run.x } else { 0.0 },
            y: if run.y.is_finite() { run.y } else { 0.0 },
            font_size: if run.font_size.is_finite() {
                run.font_size.clamp(1.0, 400.0)
            } else {
                12.0
            },
            text: run.text,
            kind: run.kind,
            order: run.order,
            newline_before: run.newline_before,
        })
        .collect();
    (sanitized, truncated)
}

fn group_lines(runs: Vec<Run>) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    for run in runs {
        let tolerance = (run.font_size * 0.3).clamp(1.5, 4.0);
        if !run.newline_before
            && let Some(line) = lines
                .iter_mut()
                .rev()
                .find(|line| (line.y - run.y).abs() <= tolerance)
        {
            line.min_order = line.min_order.min(run.order);
            line.runs.push(run);
            continue;
        }
        lines.push(Line {
            y: run.y,
            min_order: run.order,
            runs: vec![run],
        });
    }
    lines.sort_by(|left, right| {
        right
            .y
            .partial_cmp(&left.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.min_order.cmp(&right.min_order))
    });
    lines
}

fn line_cells(mut line: Line) -> Vec<Cell> {
    line.runs.sort_by(|left, right| {
        left.x
            .partial_cmp(&right.x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.order.cmp(&right.order))
    });
    let mut cells: Vec<Cell> = Vec::new();
    for run in line.runs {
        let width = approximate_width(&run.text, run.font_size);
        let end = run.x + width;
        let threshold = (run.font_size * 1.8).max(6.0);
        let start_new = match cells.last() {
            None => true,
            Some(cell) => run.x - cell.last_end > threshold,
        };
        if start_new {
            cells.push(Cell {
                x: run.x,
                last_end: end,
                text: run.text,
            });
        } else if let Some(cell) = cells.last_mut() {
            let gap = run.x - cell.last_end;
            if gap > (run.font_size * 0.15).max(0.8)
                && !cell.text.ends_with([' ', '\t', '\n'])
                && !run.text.starts_with([' ', '\t', '\n'])
            {
                cell.text.push(' ');
            }
            cell.text.push_str(&run.text);
            cell.last_end = cell.last_end.max(end);
        }
    }
    cells
}

fn columns_align(reference: &[Cell], row: &[Cell], tolerance: f64) -> bool {
    reference.len() == row.len()
        && reference
            .iter()
            .zip(row)
            .all(|(left, right)| (left.x - right.x).abs() <= tolerance)
}

fn table_tolerance(row: &[Cell]) -> f64 {
    // Columns are identified by their x starts; allow modest jitter from
    // kerning/rounding while rejecting unrelated layouts.
    let mut tolerance = 12.0f64;
    if let Some(cell) = row.first()
        && let Some(second) = row.get(1)
    {
        tolerance = tolerance.min((second.x - cell.x).abs().max(4.0));
    }
    tolerance
}

fn clean_cell(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn push_bounded(out: &mut String, chars: &mut usize, limit: usize, text: &str) -> bool {
    if *chars >= limit {
        return false;
    }
    let available = limit - *chars;
    let mut added = 0usize;
    for character in text.chars() {
        if added >= available {
            return false;
        }
        out.push(character);
        added += 1;
    }
    *chars += added;
    true
}

pub(super) fn layout_page(runs: Vec<PositionedRun>, max_chars: usize) -> LayoutResult {
    let expected = runs
        .iter()
        .map(|run| run.text.chars().count())
        .sum::<usize>();
    let (runs, mut truncated) = sanitize(runs);
    let text_chars = runs
        .iter()
        .filter(|run| run.kind == RunKind::Text)
        .map(|run| run.text.chars().count())
        .fold(0usize, usize::saturating_add)
        .min(max_chars);
    let lines: Vec<(f64, Vec<Cell>)> = group_lines(runs)
        .into_iter()
        .map(|line| (line.y, line_cells(line)))
        .filter(|(_, cells)| !cells.is_empty())
        .collect();

    let mut out = String::new();
    let mut out_chars = 0usize;
    let mut tables = 0usize;
    let mut index = 0usize;
    while index < lines.len() {
        let (_, cells) = &lines[index];
        if cells.len() >= 2 && cells.len() <= MAX_TABLE_COLUMNS {
            let tolerance = table_tolerance(cells);
            let mut end = index + 1;
            while end < lines.len()
                && lines[end].1.len() == cells.len()
                && columns_align(cells, &lines[end].1, tolerance)
            {
                end += 1;
            }
            if end - index >= 2 {
                tables += 1;
                if !out.is_empty() && !push_bounded(&mut out, &mut out_chars, max_chars, "\n") {
                    truncated = true;
                }
                let mut _width = 0usize;
                for (row_index, (_, row)) in lines[index..end].iter().enumerate() {
                    let rendered: Vec<String> = row
                        .iter()
                        .map(|cell| clean_cell(&cell.text).replace('|', "\\|"))
                        .collect();
                    _width = _width.max(rendered.len());
                    let row_text = format!("| {} |", rendered.join(" | "));
                    if !out.is_empty() && !push_bounded(&mut out, &mut out_chars, max_chars, "\n") {
                        truncated = true;
                        break;
                    }
                    if !push_bounded(&mut out, &mut out_chars, max_chars, &row_text) {
                        truncated = true;
                        break;
                    }
                    if row_index == 0 {
                        let separator = format!("|{}", " --- |".repeat(rendered.len()));
                        if !push_bounded(&mut out, &mut out_chars, max_chars, "\n")
                            || !push_bounded(&mut out, &mut out_chars, max_chars, &separator)
                        {
                            truncated = true;
                            break;
                        }
                    }
                }
                index = end;
                continue;
            }
        }
        let text = cells
            .iter()
            .map(|cell| clean_cell(&cell.text))
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !text.is_empty() {
            if !out.is_empty() && !push_bounded(&mut out, &mut out_chars, max_chars, "\n") {
                truncated = true;
                break;
            }
            if !push_bounded(&mut out, &mut out_chars, max_chars, &text) {
                truncated = true;
                break;
            }
        }
        index += 1;
    }
    if expected > 0 && out_chars >= max_chars && expected > out_chars {
        truncated = true;
    }
    let text = out.trim_end_matches([' ', '\n', '\t']).to_owned();
    LayoutResult {
        text,
        text_chars,
        tables,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(x: f64, y: f64, text: &str, order: usize) -> PositionedRun {
        PositionedRun {
            x,
            y,
            font_size: 10.0,
            text: text.to_owned(),
            kind: RunKind::Text,
            order,
            newline_before: false,
        }
    }

    #[test]
    fn reconstructs_aligned_table_rows_as_markdown() {
        let runs = vec![
            run(72.0, 720.0, "Name", 0),
            run(180.0, 720.0, "Score", 1),
            run(72.0, 700.0, "Alice", 2),
            run(180.0, 700.0, "95", 3),
        ];
        let layout = layout_page(runs, 10_000);
        assert_eq!(
            layout.text,
            "| Name | Score |\n| --- | --- |\n| Alice | 95 |"
        );
        assert_eq!(layout.tables, 1);
        assert_eq!(layout.text_chars, 16);
    }

    #[test]
    fn joins_lines_in_visual_order_and_space_separates_columns() {
        let runs = vec![
            run(72.0, 700.0, "second", 0),
            run(72.0, 720.0, "first", 1),
            run(150.0, 700.0, "value", 2),
        ];
        let layout = layout_page(runs, 10_000);
        assert_eq!(layout.text, "first\nsecond value");
        assert_eq!(layout.tables, 0);
    }
}
