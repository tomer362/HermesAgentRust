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
    render_numbered_menu_with_pricing(models, current, title, None)
}

/// Numbered model menu with optional cached pricing columns
/// (`auth_model_picker.ModelPicker`): input/output per-Mtok prices, `★` sale rows with the
/// discount percent and original prices. Without pricing the output is identical to
/// [`render_numbered_menu`].
pub fn render_numbered_menu_with_pricing(
    models: &[String],
    current: &str,
    title: &str,
    pricing: Option<&Value>,
) -> String {
    let ordered = picker_order(models, current);
    let pricing_object = pricing.and_then(Value::as_object);
    let price_text = |model: &str, key: &str| -> String {
        pricing_object
            .and_then(|map| map.get(model))
            .and_then(|row| row.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("?")
            .to_owned()
    };
    let has_pricing = pricing_object.is_some_and(|map| {
        ordered.iter().any(|model| {
            map.get(model).is_some_and(|row| {
                ["input", "output"].iter().any(|key| {
                    row.get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                })
            })
        })
    });
    let discount_for = |model: &str| -> Option<i64> {
        pricing_object
            .and_then(|map| map.get(model))
            .and_then(|row| row.get("discount_percent"))
            .and_then(Value::as_i64)
    };
    let any_sale = has_pricing && ordered.iter().any(|model| discount_for(model).is_some());
    let price_column = |model: &str| {
        let input = price_text(model, "input");
        let output = price_text(model, "output");
        (input, output)
    };
    let in_width = ordered
        .iter()
        .map(|model| {
            let (input, output) = price_column(model);
            input.len().max(output.len()).max("In".len()).max(3)
        })
        .max()
        .unwrap_or(3);
    let out_width = in_width;
    let name_width = ordered
        .iter()
        .map(|model| model.chars().count())
        .max()
        .unwrap_or(0)
        + 2;

    let mut out = String::new();
    out.push_str(title);
    out.push('\n');
    if has_pricing {
        out.push_str(&format!(
            "  {:<name_width$}  {:>in_width$}  {:>out_width$}  $/Mtok",
            "Model", "In", "Out"
        ));
        if any_sale {
            out.push_str("  \u{2605} = on sale");
        }
        out.push('\n');
    }
    for (index, model) in ordered.iter().enumerate() {
        let marker = if model == current {
            "  \u{2190} currently in use"
        } else {
            ""
        };
        let line = if has_pricing {
            let (input, output) = price_column(model);
            let sale = discount_for(model);
            let prefix = if sale.is_some() { "\u{2605} " } else { "  " };
            let name = format!("{prefix}{}", model);
            let mut line = format!(
                "  {}. {name:<name_width$}  {input:>in_width$}  {output:>out_width$}",
                index + 1
            );
            if let Some(percent) = sale {
                line.push_str(&format!("  -{percent}%"));
                let row = pricing_object.and_then(|map| map.get(model));
                let was = |key: &str| {
                    row.and_then(|row| row.get(key))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .unwrap_or("")
                        .to_owned()
                };
                let was_input = was("was_input");
                let was_output = was("was_output");
                if !was_input.is_empty() || !was_output.is_empty() {
                    line.push_str(&format!("  was {was_input}/{was_output}"));
                }
            }
            line.push_str(marker);
            line
        } else {
            format!("  {}. {model}{marker}", index + 1)
        };
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!(
        "  {}. Enter custom model name\n",
        ordered.len() + 1
    ));
    out.push_str(&format!("  {}. Skip (keep current)\n", ordered.len() + 2));
    out
}

/// Split Nous models into `(selectable, unavailable)` for a free-tier account
/// (`models.partition_nous_models_by_tier`): when cached pricing is present, rows that are not
/// explicitly free render grayed out/unselectable with an upgrade link. Without pricing every
/// row stays selectable (unknown/error never blocks users).
pub fn partition_models_by_tier(
    models: &[String],
    pricing: &Value,
    free_tier: bool,
) -> (Vec<String>, Vec<String>) {
    let Some(rows) = pricing.as_object().filter(|rows| !rows.is_empty()) else {
        return (models.to_vec(), Vec::new());
    };
    if !free_tier {
        return (models.to_vec(), Vec::new());
    }
    let is_free = |model: &str| {
        rows.get(model)
            .and_then(|row| row.get("free"))
            .and_then(Value::as_bool)
            == Some(true)
    };
    let mut selectable = Vec::new();
    let mut unavailable = Vec::new();
    for model in models {
        if is_free(model) {
            selectable.push(model.clone());
        } else {
            unavailable.push(model.clone());
        }
    }
    (selectable, unavailable)
}

/// [`render_numbered_menu_with_pricing`] plus the upstream free-tier unavailable block: a dim
/// footer (`Unavailable models (requires paid tier — upgrade at <portal>)`) followed by the
/// unnumbered rows (`auth_model_picker._prompt_model_selection`).
#[allow(clippy::too_many_arguments)]
pub fn render_numbered_menu_with_pricing_and_unavailable(
    models: &[String],
    current: &str,
    title: &str,
    pricing: Option<&Value>,
    unavailable: &[String],
    portal_url: &str,
    unavailable_message: &str,
) -> String {
    let mut out = render_numbered_menu_with_pricing(models, current, title, pricing);
    if unavailable.is_empty() {
        return out;
    }
    let portal = if portal_url.trim().is_empty() {
        "https://portal.nousresearch.com"
    } else {
        portal_url.trim().trim_end_matches('/')
    };
    let footer = if unavailable_message.trim().is_empty() {
        format!("Unavailable models (requires paid tier \u{2014} upgrade at {portal})")
    } else {
        unavailable_message.trim().to_owned()
    };
    out.push('\n');
    out.push_str(&format!("  \u{2500}\u{2500} {footer} \u{2500}\u{2500}\n"));
    for model in unavailable {
        let price = pricing
            .and_then(Value::as_object)
            .and_then(|map| map.get(model));
        let input = price
            .and_then(|row| row.get("input"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let output = price
            .and_then(|row| row.get("output"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if input.is_empty() && output.is_empty() {
            out.push_str(&format!("      {model}\n"));
        } else {
            out.push_str(&format!("      {model}  {input}  {output}\n"));
        }
    }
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
    fn pricing_columns_and_sale_chrome_render_without_changing_unpriced_output() {
        let models = vec!["b".to_owned(), "a".to_owned()];
        let plain = render_numbered_menu(&models, "a", "Select default model:");
        assert_eq!(
            plain,
            render_numbered_menu_with_pricing(&models, "a", "Select default model:", None)
        );
        let pricing = json!({
            "a": {"input": "$1.00", "output": "$2.00", "discount_percent": 50,
                  "was_input": "$2.00", "was_output": "$4.00"},
            "b": {"input": "$3.00", "output": "$6.00"}
        });
        let menu = render_numbered_menu_with_pricing(
            &models,
            "a",
            "Select default model:",
            Some(&pricing),
        );
        assert!(menu.contains("Model"), "{menu}");
        assert!(menu.contains("$/Mtok"), "{menu}");
        assert!(menu.contains("\u{2605} = on sale"), "{menu}");
        assert!(menu.contains("\u{2605} a"), "{menu}");
        assert!(menu.contains("$1.00"), "{menu}");
        assert!(menu.contains("$2.00"), "{menu}");
        assert!(menu.contains("-50%"), "{menu}");
        assert!(menu.contains("was $2.00/$4.00"), "{menu}");
        assert!(menu.contains("currently in use"), "{menu}");
        assert!(menu.contains("b"), "{menu}");
        // A model missing from the pricing map still renders with unknown-price cells.
        let partial = json!({"a": {"input": "$1.00", "output": ""}});
        let menu =
            render_numbered_menu_with_pricing(&models, "", "Select default model:", Some(&partial));
        assert!(menu.contains("?"), "{menu}");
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
