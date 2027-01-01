//! Pure cua-driver result parsers shared by the MCP/CLI transports (upstream
//! `tools/computer_use/cua_backend_parse.py`). No I/O or module state.

use crate::computer_use::UIElement;

/// Parse `get_window_state` AX-tree Markdown lines:
/// `[N] AXRole = "value"`, `"quoted"`, `(paren)` (not a pure-digit order index), or trailing
/// `(order) id=Label`. Bounds are always `[0, 0, 0, 0]` (markdown carries none) which is fine
/// for element-index clicks since the driver resolves the frame.
pub fn parse_elements_from_tree(markdown: &str) -> Vec<UIElement> {
    let mut elements = Vec::new();
    for line in markdown.lines() {
        if let Some(element) = parse_element_line(line) {
            elements.push(element);
        }
    }
    elements
}

fn parse_quoted(rest: &str) -> Option<(String, &str)> {
    let body = rest.strip_prefix('"')?;
    let end = body.find('"')?;
    Some((body[..end].to_owned(), &body[end + 1..]))
}

fn parse_element_line(line: &str) -> Option<UIElement> {
    let mut text = line.trim_start();
    if let Some(rest) = text.strip_prefix('-') {
        if rest.starts_with(char::is_whitespace) {
            text = rest.trim_start();
        } else {
            return None;
        }
    }
    let rest = text.strip_prefix('[')?;
    let close = rest.find(']')?;
    let index: usize = rest[..close].trim().parse().ok()?;
    let after = rest[close + 1..].trim_start();
    let role_end = after
        .char_indices()
        .find(|(_, ch)| !(ch.is_alphanumeric() || *ch == '_'))
        .map(|(index, _)| index)
        .unwrap_or(after.len());
    if role_end == 0 {
        return None;
    }
    let role = after[..role_end].to_owned();
    let mut remainder = after[role_end..].trim_start();

    let mut label = String::new();
    if let Some(value) = remainder.strip_prefix('=') {
        let value = value.trim_start();
        if let Some((quoted, rest)) = parse_quoted(value) {
            label = quoted;
            remainder = rest.trim_start();
        }
    } else if remainder.starts_with('"')
        && let Some((quoted, rest)) = parse_quoted(remainder)
    {
        label = quoted;
        remainder = rest.trim_start();
    } else if remainder.starts_with('(')
        && let Some(end) = remainder.find(')')
    {
        let inner = &remainder[1..end];
        if !(!inner.is_empty() && inner.chars().all(|ch| ch.is_ascii_digit())) {
            label = inner.to_owned();
            remainder = remainder[end + 1..].trim_start();
        }
    }

    // Optional `(order)` index before `id=Label`.
    if remainder.starts_with('(')
        && let Some(end) = remainder.find(')')
    {
        let inner = &remainder[1..end];
        if !inner.is_empty() && inner.chars().all(|ch| ch.is_ascii_digit()) {
            remainder = remainder[end + 1..].trim_start();
        }
    }
    if let Some(id_rest) = remainder.strip_prefix("id=") {
        let end = id_rest
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace() || matches!(ch, '[' | ']'))
            .map(|(index, _)| index)
            .unwrap_or(id_rest.len());
        let id_label = &id_rest[..end];
        if label.is_empty() && !id_label.is_empty() {
            label = id_label.to_owned();
        }
    }

    Some(UIElement {
        index,
        role,
        label,
        bounds: [0, 0, 0, 0],
        app: String::new(),
        pid: 0,
        window_id: 0,
        element_token: None,
    })
}

/// Window title fallback: the first `AXWindow` element's label (drivers that return only
/// elements/markdown omit the separate title field).
pub fn window_title_from_elements(elements: &[UIElement]) -> String {
    elements
        .iter()
        .find(|element| element.role == "AXWindow")
        .map(|element| element.label.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_markdown_ax_tree_line_forms_and_ignores_junk() {
        let markdown = "\
[1] AXWindow \"Demo Window\"
- [2] AXTextField = \"hello\"
  [3] AXButton (Submit)
[4] AXCheckBox (12) id=Remember
[5] AXButton (42)
[6] AXStaticText \"quoted\"
not an element line
[bad] AXButton \"x\"";
        let elements = parse_elements_from_tree(markdown);
        assert_eq!(elements.len(), 6);
        assert_eq!(elements[0].index, 1);
        assert_eq!(elements[0].role, "AXWindow");
        assert_eq!(elements[0].label, "Demo Window");
        assert_eq!(elements[1].index, 2);
        assert_eq!(elements[1].role, "AXTextField");
        assert_eq!(elements[1].label, "hello");
        assert_eq!(elements[2].label, "Submit");
        assert_eq!(elements[3].label, "Remember");
        // Pure-digit parenthesised group is an order index, not a label.
        assert_eq!(elements[4].label, "");
        assert_eq!(elements[5].label, "quoted");
        assert_eq!(elements[0].bounds, [0, 0, 0, 0]);
        assert_eq!(window_title_from_elements(&elements), "Demo Window");
    }

    #[test]
    fn window_title_falls_back_to_empty_without_axwindow() {
        let elements = parse_elements_from_tree("[1] AXButton \"OK\"");
        assert_eq!(elements.len(), 1);
        assert_eq!(window_title_from_elements(&elements), "");
    }
}
