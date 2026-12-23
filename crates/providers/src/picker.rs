//! Non-interactive and numbered-menu model picker helpers (`hermes_cli/auth_model_picker.py`,
//! `/model` picker ordering).
//!
//! The interactive surfaces render the same order: the current model first (when present), the
//! remaining ids deduplicated in catalog order, then numbered "custom" and "skip" rows. Selection
//! parsing is pure so callers can inject stdin/stdout in tests.

use serde_json::{Value, json};

use crate::catalog;

/// Current model first (when it is part of `models`), then the remaining ids in order, deduped
/// case-insensitively through the picker alias key.
pub fn picker_order<S: AsRef<str>>(models: &[S], current: &str) -> Vec<String> {
    let mut ordered = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if !current.trim().is_empty() && models.iter().any(|model| model.as_ref() == current) {
        ordered.push(current.to_owned());
        seen.insert(catalog::model_alias_canonical(current));
    }
    for model in models {
        let model = model.as_ref();
        if seen.insert(catalog::model_alias_canonical(model)) {
            ordered.push(model.to_owned());
        }
    }
    ordered
}

/// What the user picked from a numbered model menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PickerChoice {
    /// 0-based index into the ordered model list.
    Model(usize),
    Custom,
    Skip,
    Invalid,
}

impl PickerChoice {
    pub fn model_id<'a>(&self, ordered: &'a [String]) -> Option<&'a str> {
        match self {
            Self::Model(index) => ordered.get(*index).map(String::as_str),
            _ => None,
        }
    }
}

/// Parse a line from the numbered picker. Rows are `1..=n` (models), `n+1` (custom) and
/// `n+2` (skip); Enter/empty is skip (default).
pub fn parse_choice(raw: &str, model_count: usize) -> PickerChoice {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return PickerChoice::Skip;
    }
    let Ok(number) = trimmed.parse::<usize>() else {
        return PickerChoice::Invalid;
    };
    if (1..=model_count).contains(&number) {
        return PickerChoice::Model(number - 1);
    }
    if number == model_count + 1 {
        return PickerChoice::Custom;
    }
    if number == model_count + 2 {
        return PickerChoice::Skip;
    }
    PickerChoice::Invalid
}

/// Render the numbered picker text (used by `hermes model` and tests).
pub fn render_numbered_menu(models: &[String], current: &str, title: &str) -> String {
    let ordered = picker_order(models, current);
    let mut out = String::new();
    out.push_str(title);
    out.push('\n');
    for (index, model) in ordered.iter().enumerate() {
        let marker = if model == current {
            "  \u{2190} currently in use"
        } else {
            ""
        };
        out.push_str(&format!("  {}. {model}{marker}\n", index + 1));
    }
    out.push_str(&format!(
        "  {}. Enter custom model name\n",
        ordered.len() + 1
    ));
    out.push_str(&format!("  {}. Skip (keep current)\n", ordered.len() + 2));
    out
}

/// Resolve one picker interaction from a request + an injected answer line. `requested_model`
/// is the non-interactive `--model` value; `input` is `None` for a non-interactive run and
/// otherwise the line read from the prompt.
pub fn resolve_selection(
    models: &[String],
    current: &str,
    requested_model: Option<&str>,
    input: Option<&str>,
) -> Option<String> {
    if let Some(requested) = requested_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return Some(requested.to_owned());
    }
    let input = input?;
    let ordered = picker_order(models, current);
    match parse_choice(input, ordered.len()) {
        PickerChoice::Model(index) => ordered.get(index).cloned(),
        PickerChoice::Custom => {
            let custom = input.trim().strip_prefix("custom:").unwrap_or("").trim();
            (!custom.is_empty()).then(|| custom.to_owned())
        }
        PickerChoice::Skip | PickerChoice::Invalid => None,
    }
}

/// One provider row for `hermes model --json` / dashboard `model.options`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderOptionRow {
    pub slug: String,
    pub label: String,
    pub description: String,
    pub models: Vec<String>,
    pub default_model: String,
    pub authenticated: bool,
    pub is_current: bool,
    pub is_user_defined: bool,
    pub key_env: Vec<String>,
    pub source: String,
}

impl ProviderOptionRow {
    pub fn to_json(&self) -> Value {
        json!({
            "slug": self.slug,
            "name": self.label,
            "label": self.label,
            "description": self.description,
            "provider": self.slug,
            "models": self.models,
            "default_model": self.default_model,
            "authenticated": self.authenticated,
            "is_current": self.is_current,
            "is_user_defined": self.is_user_defined,
            "key_env": self.key_env.first().map(String::as_str).unwrap_or(""),
            "env_vars": self.key_env,
            "catalog_source": self.source,
        })
    }
}

/// Finalize picker rows: current provider first, then rows with more models, then label.
/// Rows with no models are kept only when they are custom/current (matching the upstream picker
/// filter's explicit custom exception).
pub fn finalize_rows(rows: Vec<ProviderOptionRow>) -> Vec<ProviderOptionRow> {
    let mut rows: Vec<ProviderOptionRow> = rows
        .into_iter()
        .filter(|row| !row.models.is_empty() || row.is_user_defined || row.is_current)
        .collect();
    rows.sort_by(|a, b| {
        (!a.is_current)
            .cmp(&(!b.is_current))
            .then_with(|| b.models.len().cmp(&a.models.len()))
            .then_with(|| a.slug.cmp(&b.slug))
    });
    rows
}

/// Build the `{providers, model, provider}` shape from rows.
pub fn options_payload(
    rows: Vec<ProviderOptionRow>,
    current_model: &str,
    current_provider: &str,
) -> Value {
    json!({
        "providers": finalize_rows(rows).iter().map(ProviderOptionRow::to_json).collect::<Vec<_>>(),
        "model": current_model,
        "provider": current_provider,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_puts_current_first_and_dedupes() {
        let ordered = picker_order(&["a", "b", "a", "kimi-k3"], "b");
        assert_eq!(ordered, ["b", "a", "kimi-k3"]);
        assert_eq!(picker_order(&["a"], "missing"), ["a"]);
    }

    #[test]
    fn numbered_choice_parses_model_custom_skip_and_invalid() {
        assert_eq!(parse_choice("1", 2), PickerChoice::Model(0));
        assert_eq!(parse_choice("2\n", 2), PickerChoice::Model(1));
        assert_eq!(parse_choice("3", 2), PickerChoice::Custom);
        assert_eq!(parse_choice("4", 2), PickerChoice::Skip);
        assert_eq!(parse_choice("", 2), PickerChoice::Skip);
        assert_eq!(parse_choice("9", 2), PickerChoice::Invalid);
        assert_eq!(parse_choice("nope", 2), PickerChoice::Invalid);
    }

    #[test]
    fn non_interactive_request_beats_prompt_and_skip_keeps_current() {
        let models = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(
            resolve_selection(&models, "b", Some("z"), Some("1")),
            Some("z".to_owned())
        );
        assert_eq!(
            resolve_selection(&models, "b", None, Some("1")),
            Some("b".to_owned())
        );
        assert_eq!(resolve_selection(&models, "b", None, Some("\n")), None);
        assert_eq!(resolve_selection(&models, "b", None, None), None);
    }

    #[test]
    fn rows_finalize_current_first_and_drop_empty_noncustom() {
        let row = |slug: &str, models: &[&str], current: bool, custom: bool| ProviderOptionRow {
            slug: slug.into(),
            label: slug.into(),
            description: String::new(),
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            default_model: models.first().copied().unwrap_or("").to_owned(),
            authenticated: true,
            is_current: current,
            is_user_defined: custom,
            key_env: Vec::new(),
            source: "static".into(),
        };
        let rows = finalize_rows(vec![
            row("a", &["m1", "m2"], false, false),
            row("b", &["m1"], false, false),
            row("empty", &[], false, false),
            row("cur", &["m"], true, false),
            row("custom", &[], false, true),
        ]);
        let slugs: Vec<&str> = rows.iter().map(|row| row.slug.as_str()).collect();
        assert_eq!(slugs, ["cur", "a", "b", "custom"]);
    }
}
