//! Telegram interactive model and choice pickers (inline keyboards edited in place).
//!
//! Ports `send_model_picker`, `send_choice_picker`, the `mp:/mpg:/mpv:/mm:/mc:/mb/mx/mg:` and
//! `cp:` callback handlers, and the paginated provider/model keyboard builders from upstream
//! `plugins/platforms/telegram/adapter.py`. Picker state is bound to the sent message id so a card
//! left visible after a restart can never answer a newer picker in the same chat, and every
//! callback tap is acknowledged even when the in-place edit fails.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::TelegramPlatform;
use super::format::{escape_markdown_v2, markdown_to_markdown_v2};
use super::interactions::{InlineButton, inline_keyboard, rows_of_two};
use crate::platform::{SendErrorKind, SendResult};

pub const MODEL_PAGE_SIZE: usize = 8;
pub const PROVIDER_PAGE_SIZE: usize = 10;
const PICKER_STATE_MAX: usize = 100;

const EXPIRED_MODEL_TOAST: &str = "Picker expired — use /model again.";
const EXPIRED_CHOICE_TOAST: &str = "Picker expired — run the command again.";
const EXPIRED_GENERIC_TOAST: &str = "Picker expired.";
const INVALID_SELECTION_TOAST: &str = "Invalid selection.";
const INVALID_MODEL_INDEX_TOAST: &str = "Invalid model index.";
const INVALID_PAGE_TOAST: &str = "Invalid page.";
const PROVIDER_NOT_FOUND_TOAST: &str = "Provider not found.";
const GROUP_NOT_FOUND_TOAST: &str = "Group not found.";
const SWITCHED_TOAST: &str = "Model switched!";
const SWITCH_FAILED_TOAST: &str = "Switch failed.";
const CONFIRM_SELECTION_TOAST: &str = "Confirm model selection";
const SWITCH_ANYWAY_LABEL: &str = "Switch anyway";
const CANCELLED_TEXT: &str = "Model selection cancelled.";
const REQUESTER_REFUSAL: &str = "Only the person who opened this picker can use it.";

/// Future returned by a model selection callback.
pub type ModelSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Callback invoked when the user picks a model (`chat_id`, `model_id`, `provider_slug`).
pub type ModelSelectedCallback =
    Arc<dyn Fn(String, String, String) -> ModelSelectedFuture + Send + Sync>;

/// Selection warning returned by a host-provided guard (expensive model, policy, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWarning {
    pub title: String,
    pub message: String,
}

/// Warning guard callback: `(provider_slug, model_id)` -> optional confirmation warning.
pub type ModelWarningCallback = Arc<
    dyn Fn(String, String) -> Pin<Box<dyn Future<Output = Option<ModelWarning>> + Send>>
        + Send
        + Sync,
>;

/// Future returned by a choice selection callback.
pub type ChoiceSelectedFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
/// Callback invoked when the user picks a flat choice (`chat_id`, `value`).
pub type ChoiceSelectedCallback = Arc<dyn Fn(String, String) -> ChoiceSelectedFuture + Send + Sync>;

#[derive(Clone)]
pub(super) struct ModelPickerState {
    pub msg_id: Option<String>,
    pub providers: Vec<Value>,
    pub session_key: String,
    pub on_model_selected: Option<ModelSelectedCallback>,
    pub current_model: String,
    pub current_provider: String,
    pub requester_id: Option<String>,
    pub provider_page: usize,
    pub selected_provider: String,
    pub selected_provider_name: String,
    pub model_list: Vec<String>,
    pub model_page: usize,
}

#[derive(Clone)]
pub(super) struct ChoicePickerState {
    pub msg_id: Option<String>,
    pub choices: Vec<Value>,
    pub session_key: String,
    pub on_choice_selected: Option<ChoiceSelectedCallback>,
    pub requester_id: Option<String>,
}

#[derive(Debug, Clone)]
struct PageMeta {
    page: usize,
    total_pages: usize,
    start: usize,
    page_info: String,
}

fn format_choice_page<T: Clone>(items: &[T], page: usize, per_page: usize) -> (Vec<T>, PageMeta) {
    let per_page = per_page.max(1);
    let total = items.len();
    let total_pages = total.div_ceil(per_page).max(1);
    let page = page.min(total_pages - 1);
    let start = page * per_page;
    let end = (start + per_page).min(total);
    let page_info = if total_pages > 1 {
        format!(" ({}–{} of {total})", start + 1, end)
    } else {
        String::new()
    };
    (
        items[start..end].to_vec(),
        PageMeta {
            page,
            total_pages,
            start,
            page_info,
        },
    )
}

fn format_markdown_v2_always(source: &str) -> String {
    markdown_to_markdown_v2(source).unwrap_or_else(|| escape_markdown_v2(source))
}

fn provider_slug(provider: &Value) -> String {
    provider
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn provider_name(provider: &Value) -> String {
    provider
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            let slug = provider_slug(provider);
            if slug.is_empty() {
                "provider".to_owned()
            } else {
                slug
            }
        })
}

fn provider_models(provider: &Value) -> Vec<String> {
    provider
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
        .collect()
}

fn provider_total(provider: &Value) -> u64 {
    provider
        .get("total_models")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| provider_models(provider).len() as u64)
}

fn provider_is_current(provider: &Value) -> bool {
    provider
        .get("is_current")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn provider_button(provider: &Value) -> InlineButton {
    let count = provider_total(provider);
    let mut label = format!("{} ({count})", provider_name(provider));
    if provider_is_current(provider) {
        label = format!("✓ {label}");
    }
    InlineButton::new(label, format!("mp:{}", provider_slug(provider)))
}

fn picker_nav_row(page: usize, total_pages: usize, prefix: &str) -> Vec<InlineButton> {
    let mut row = Vec::new();
    if page > 0 {
        row.push(InlineButton::new(
            "◀ Prev",
            format!("{prefix}:{}", page - 1),
        ));
    }
    row.push(InlineButton::new(
        format!("{}/{}", page + 1, total_pages),
        "mx:noop",
    ));
    if page + 1 < total_pages {
        row.push(InlineButton::new(
            "Next ▶",
            format!("{prefix}:{}", page + 1),
        ));
    }
    row
}

fn picker_back_cancel_row() -> Vec<InlineButton> {
    vec![
        InlineButton::new("◀ Back", "mb"),
        InlineButton::new("✗ Cancel", "mx"),
    ]
}

fn paged_keyboard(
    buttons: Vec<InlineButton>,
    meta: &PageMeta,
    nav_prefix: &str,
    tail: Vec<InlineButton>,
    columns: usize,
) -> Value {
    let mut rows: Vec<Vec<InlineButton>> = if columns == 2 {
        rows_of_two(buttons)
    } else {
        buttons.into_iter().map(|button| vec![button]).collect()
    };
    if meta.total_pages > 1 {
        rows.push(picker_nav_row(meta.page, meta.total_pages, nav_prefix));
    }
    rows.push(tail);
    inline_keyboard(&rows)
}

fn build_provider_keyboard(providers: &[Value], page: usize) -> (Value, String) {
    use hermes_providers::catalog::{PickerRow, group_providers};
    let mut by_lower = std::collections::HashMap::new();
    let mut slugs = Vec::new();
    for provider in providers {
        let slug = provider_slug(provider);
        if slug.is_empty() {
            continue;
        }
        slugs.push(slug.clone());
        by_lower
            .entry(slug.to_ascii_lowercase())
            .or_insert(provider);
    }
    let slug_refs: Vec<&str> = slugs.iter().map(String::as_str).collect();
    let mut buttons = Vec::new();
    for row in group_providers(&slug_refs) {
        match row {
            PickerRow::Group {
                group_id,
                label,
                members,
                ..
            } => {
                let present: Vec<&Value> = members
                    .iter()
                    .filter_map(|member| by_lower.get(*member).copied())
                    .collect();
                if present.is_empty() {
                    continue;
                }
                let count: u64 = present
                    .iter()
                    .map(|provider| provider_total(provider))
                    .sum();
                let mut label = format!("{label} ▸ ({count})");
                if present.iter().any(|provider| provider_is_current(provider)) {
                    label = format!("✓ {label}");
                }
                buttons.push(InlineButton::new(label, format!("mpg:{group_id}")));
            }
            PickerRow::Single { slug } => {
                if let Some(provider) = by_lower.get(&slug.to_ascii_lowercase()).copied() {
                    buttons.push(provider_button(provider));
                }
            }
        }
    }
    let (page_buttons, meta) = format_choice_page(&buttons, page, PROVIDER_PAGE_SIZE);
    (
        paged_keyboard(
            page_buttons,
            &meta,
            "mpv",
            vec![InlineButton::new("✗ Cancel", "mx")],
            2,
        ),
        meta.page_info,
    )
}

fn model_label_suffix(provider: Option<&Value>, model_id: &str) -> String {
    provider
        .and_then(|provider| provider.get("model_labels"))
        .and_then(|labels| labels.get(model_id))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn build_model_keyboard(
    models: &[String],
    page: usize,
    provider: Option<&Value>,
) -> (Value, PageMeta) {
    let (page_models, meta) = format_choice_page(models, page, MODEL_PAGE_SIZE);
    let labels = super::picker_labels::model_button_labels(models, &|model_id| {
        model_label_suffix(provider, model_id)
    });
    let buttons: Vec<InlineButton> = page_models
        .iter()
        .enumerate()
        .map(|(offset, _)| {
            let index = meta.start + offset;
            let label = labels
                .get(index)
                .cloned()
                .unwrap_or_else(|| models[index].clone());
            InlineButton::new(label, format!("mm:{index}"))
        })
        .collect();
    (
        paged_keyboard(buttons, &meta, "mg", picker_back_cancel_row(), 1),
        meta,
    )
}

fn provider_list_text(current_model: &str, provider_label: &str, page_info: &str) -> String {
    let model = if current_model.trim().is_empty() {
        "unknown"
    } else {
        current_model.trim()
    };
    let provider = if provider_label.trim().is_empty() {
        "unknown"
    } else {
        provider_label.trim()
    };
    format!(
        "⚙ **Model Configuration**\n\nCurrent model: `{model}`\nProvider: {provider}\n\nSelect a provider:{page_info}"
    )
}

fn provider_display_label(slug: &str) -> String {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        "unknown".to_owned()
    } else {
        hermes_providers::catalog::provider_label(trimmed)
    }
}

fn model_page_text(state: &ModelPickerState, meta: &PageMeta) -> String {
    let provider = state
        .providers
        .iter()
        .find(|provider| provider_slug(provider) == state.selected_provider);
    let total = provider
        .map(provider_total)
        .unwrap_or(state.model_list.len() as u64);
    let shown = state.model_list.len() as u64;
    let extra = if total > shown {
        format!(
            "\n*{} more available — type `/model <name>` directly*",
            total - shown
        )
    } else {
        String::new()
    };
    let plan_line = provider
        .and_then(|provider| provider.get("plan_line"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| format!("\n⚠️ {line}"))
        .unwrap_or_default();
    let name = if state.selected_provider_name.trim().is_empty() {
        state.selected_provider.as_str()
    } else {
        state.selected_provider_name.as_str()
    };
    format!(
        "⚙ **Model Configuration**\n\nProvider: **{name}**{}{plan_line}\nSelect a model:{extra}",
        meta.page_info
    )
}

fn requester_for(metadata: Option<&Value>) -> Option<String> {
    metadata
        .and_then(|metadata| {
            metadata
                .get("user_id")
                .or_else(|| metadata.get("author_id"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

impl TelegramPlatform {
    fn model_picker_states(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, ModelPickerState>> {
        self.model_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn choice_picker_states(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, ChoicePickerState>> {
        self.choice_picker_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn send_picker_card(
        &self,
        chat_id: &str,
        markdown: &str,
        keyboard: &Value,
        metadata: Option<&Value>,
    ) -> SendResult {
        let text = format_markdown_v2_always(markdown);
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "MarkdownV2",
            "reply_markup": keyboard,
        });
        super::apply_topic_fields_json(&mut body, metadata);
        match self.send_once(&body).await {
            Ok(message) => match super::result_message_id(message) {
                Some(id) => SendResult::ok(Some(id)),
                None => SendResult::failed(
                    "Telegram message response missing id",
                    SendErrorKind::Unknown,
                ),
            },
            Err(error) => {
                let mut failed = SendResult::failed(error.to_string(), error.kind());
                failed.retry_after_secs = error.retry_after;
                failed
            }
        }
    }

    async fn answer_picker_tap(
        &self,
        query: &super::interactions::CallbackQuery,
        toast: Option<&str>,
    ) {
        self.answer_callback_query(&query.id, toast, false).await;
    }

    async fn edit_picker_message(
        &self,
        query: &super::interactions::CallbackQuery,
        markdown: &str,
        keyboard: Option<&Value>,
    ) {
        let Some(message_id) = query.message_id.as_deref() else {
            return;
        };
        let text = format_markdown_v2_always(markdown);
        let mut body = json!({
            "chat_id": query.chat_id,
            "message_id": message_id.parse::<i64>().map_or_else(
                |_| json!(message_id),
                |id| json!(id),
            ),
            "text": text,
            "parse_mode": "MarkdownV2",
            "reply_markup": keyboard.cloned().unwrap_or_else(|| json!({"inline_keyboard": []})),
        });
        if let Some(thread) = query
            .thread_id
            .as_deref()
            .and_then(|thread| thread.parse::<i64>().ok())
        {
            body["message_thread_id"] = json!(thread);
        }
        if let Err(error) = self
            .call("editMessageText", &body, Duration::from_secs(15))
            .await
        {
            let description = error.description.to_ascii_lowercase();
            if !description.contains("not modified") {
                eprintln!(
                    "[telegram] picker edit failed: {}",
                    super::redact(&error.to_string(), self.token())
                );
            }
        }
    }

    async fn edit_picker_result(&self, query: &super::interactions::CallbackQuery, text: &str) {
        let Some(message_id) = query.message_id.as_deref() else {
            return;
        };
        let message_id_value = message_id
            .parse::<i64>()
            .map_or_else(|_| json!(message_id), |id| json!(id));
        let formatted = format_markdown_v2_always(text);
        let body = json!({
            "chat_id": query.chat_id,
            "message_id": message_id_value,
            "text": formatted,
            "parse_mode": "MarkdownV2",
            "reply_markup": {"inline_keyboard": []},
        });
        let result = self
            .call("editMessageText", &body, Duration::from_secs(15))
            .await;
        if let Err(error) = result {
            let description = error.description.to_ascii_lowercase();
            if description.contains("not modified") {
                return;
            }
            // MarkdownV2 refused: retry the plain result body, then give up quietly.
            let plain = json!({
                "chat_id": query.chat_id,
                "message_id": message_id_value,
                "text": text,
                "reply_markup": {"inline_keyboard": []},
            });
            if let Err(error) = self
                .call("editMessageText", &plain, Duration::from_secs(15))
                .await
            {
                let description = error.description.to_ascii_lowercase();
                if !description.contains("not modified") {
                    eprintln!(
                        "[telegram] picker result edit failed: {}",
                        super::redact(&error.to_string(), self.token())
                    );
                }
            }
        }
    }

    fn picker_state_belongs_to_message(
        &self,
        state_msg_id: Option<&str>,
        query: &super::interactions::CallbackQuery,
    ) -> bool {
        match (state_msg_id, query.message_id.as_deref()) {
            (Some(state), Some(actual)) => state == actual,
            (Some(_), None) => false,
            _ => true,
        }
    }

    /// Send an inline-keyboard model picker: provider -> model drill-down, edited in place.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_model_picker(
        &self,
        chat_id: &str,
        providers: &[Value],
        current_model: &str,
        current_provider: &str,
        session_key: &str,
        on_model_selected: Option<ModelSelectedCallback>,
        metadata: Option<&Value>,
    ) -> SendResult {
        if providers.is_empty() {
            return SendResult::failed("No providers available", SendErrorKind::BadFormat);
        }
        let (keyboard, page_info) = build_provider_keyboard(providers, 0);
        if keyboard["inline_keyboard"]
            .as_array()
            .is_none_or(|rows| rows.is_empty())
        {
            return SendResult::failed("No providers available", SendErrorKind::BadFormat);
        }
        let label = provider_display_label(current_provider);
        let text = provider_list_text(current_model, &label, &page_info);
        let result = self
            .send_picker_card(chat_id, &text, &keyboard, metadata)
            .await;
        if result.success {
            let state = ModelPickerState {
                msg_id: result.message_id.clone(),
                providers: providers.to_vec(),
                session_key: session_key.to_owned(),
                on_model_selected,
                current_model: current_model.to_owned(),
                current_provider: current_provider.to_owned(),
                requester_id: requester_for(metadata),
                provider_page: 0,
                selected_provider: String::new(),
                selected_provider_name: String::new(),
                model_list: Vec::new(),
                model_page: 0,
            };
            let mut states = self.model_picker_states();
            if states.len() >= PICKER_STATE_MAX
                && !states.contains_key(chat_id)
                && let Some(oldest) = states.keys().next().cloned()
            {
                states.remove(&oldest);
            }
            states.insert(chat_id.to_owned(), state);
        }
        result
    }

    /// Send a flat inline-keyboard picker (one tap -> one value) for `/reasoning`, `/fast`, etc.
    /// Each choice object carries `value`, optional `label` and `is_current`.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_choice_picker(
        &self,
        chat_id: &str,
        title: &str,
        choices: &[Value],
        session_key: &str,
        on_choice_selected: Option<ChoiceSelectedCallback>,
        metadata: Option<&Value>,
    ) -> SendResult {
        let buttons: Vec<InlineButton> = choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let value = choice.get("value").and_then(Value::as_str).unwrap_or("");
                let label = choice
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or(value);
                let label = if choice.get("is_current").and_then(Value::as_bool) == Some(true) {
                    format!("✓ {label}")
                } else {
                    label.to_owned()
                };
                InlineButton::new(label, format!("cp:{index}"))
            })
            .collect();
        if buttons.is_empty() {
            return SendResult::failed("No choices", SendErrorKind::BadFormat);
        }
        let keyboard = inline_keyboard(&rows_of_two(buttons));
        let result = self
            .send_picker_card(chat_id, title, &keyboard, metadata)
            .await;
        if result.success {
            let state = ChoicePickerState {
                msg_id: result.message_id.clone(),
                choices: choices.to_vec(),
                session_key: session_key.to_owned(),
                on_choice_selected,
                requester_id: requester_for(metadata),
            };
            let mut states = self.choice_picker_states();
            if states.len() >= PICKER_STATE_MAX
                && !states.contains_key(chat_id)
                && let Some(oldest) = states.keys().next().cloned()
            {
                states.remove(&oldest);
            }
            states.insert(chat_id.to_owned(), state);
        }
        result
    }

    fn picker_data_prefix(data: &str) -> bool {
        data.starts_with("mp:")
            || data.starts_with("mpg:")
            || data.starts_with("mpv:")
            || data.starts_with("mm:")
            || data.starts_with("mc:")
            || data.starts_with("mg:")
            || data.starts_with("cp:")
            || matches!(data, "mb" | "mx" | "mx:noop")
    }

    /// Handle model/choice picker callbacks. Returns `true` when `query.data` belongs to a picker.
    pub(super) async fn handle_picker_callback(
        &self,
        query: &super::interactions::CallbackQuery,
    ) -> bool {
        if !Self::picker_data_prefix(&query.data) {
            return false;
        }
        if query.data.starts_with("cp:") {
            self.handle_choice_picker_callback(query).await;
        } else {
            self.handle_model_picker_callback(query).await;
        }
        true
    }

    async fn picker_requester_refused(
        &self,
        requester: Option<&str>,
        query: &super::interactions::CallbackQuery,
    ) -> bool {
        let Some(requester) = requester else {
            return false;
        };
        if query.user_id.as_deref() == Some(requester) {
            return false;
        }
        self.answer_callback_query(&query.id, Some(REQUESTER_REFUSAL), true)
            .await;
        true
    }

    async fn show_model_page(
        &self,
        query: &super::interactions::CallbackQuery,
        mut state: ModelPickerState,
        page: usize,
    ) {
        let provider = state
            .providers
            .iter()
            .find(|provider| provider_slug(provider) == state.selected_provider)
            .cloned();
        let (keyboard, meta) = build_model_keyboard(&state.model_list, page, provider.as_ref());
        state.model_page = meta.page;
        let text = model_page_text(&state, &meta);
        self.model_picker_states()
            .insert(query.chat_id.clone(), state);
        self.answer_picker_tap(query, None).await;
        self.edit_picker_message(query, &text, Some(&keyboard))
            .await;
    }

    async fn show_provider_page(
        &self,
        query: &super::interactions::CallbackQuery,
        mut state: ModelPickerState,
        page: usize,
    ) {
        let (keyboard, page_info) = build_provider_keyboard(&state.providers, page);
        // Clamp saved page to the real range.
        let total = state.providers.len().max(1);
        let total_pages = total.div_ceil(PROVIDER_PAGE_SIZE).max(1);
        state.provider_page = page.min(total_pages - 1);
        let label = provider_display_label(&state.current_provider);
        let text = provider_list_text(&state.current_model, &label, &page_info);
        self.model_picker_states()
            .insert(query.chat_id.clone(), state);
        self.answer_picker_tap(query, None).await;
        self.edit_picker_message(query, &text, Some(&keyboard))
            .await;
    }

    async fn handle_model_picker_callback(&self, query: &super::interactions::CallbackQuery) {
        let data = query.data.as_str();
        let Some(state) = self.model_picker_states().get(&query.chat_id).cloned() else {
            self.answer_picker_tap(query, Some(EXPIRED_MODEL_TOAST))
                .await;
            return;
        };
        if !self.picker_state_belongs_to_message(state.msg_id.as_deref(), query) {
            self.answer_picker_tap(query, Some(EXPIRED_MODEL_TOAST))
                .await;
            return;
        }
        if self
            .picker_requester_refused(state.requester_id.as_deref(), query)
            .await
        {
            return;
        }
        if data == "mx:noop" {
            self.answer_picker_tap(query, None).await;
            return;
        }
        if data == "mx" {
            self.model_picker_states().remove(&query.chat_id);
            self.answer_picker_tap(query, None).await;
            self.edit_picker_result(query, CANCELLED_TEXT).await;
            return;
        }
        if data == "mb" {
            let page = state.provider_page;
            self.show_provider_page(query, state, page).await;
            return;
        }
        if let Some(raw) = data.strip_prefix("mpv:") {
            match raw.parse::<usize>() {
                Ok(page) => self.show_provider_page(query, state, page).await,
                Err(_) => {
                    self.answer_picker_tap(query, Some(INVALID_PAGE_TOAST))
                        .await
                }
            }
            return;
        }
        if let Some(raw) = data.strip_prefix("mg:") {
            match raw.parse::<usize>() {
                Ok(page) => self.show_model_page(query, state, page).await,
                Err(_) => {
                    self.answer_picker_tap(query, Some(INVALID_PAGE_TOAST))
                        .await
                }
            }
            return;
        }
        if let Some(slug) = data.strip_prefix("mp:") {
            let Some(provider) = state
                .providers
                .iter()
                .find(|provider| provider_slug(provider) == slug)
                .cloned()
            else {
                self.answer_picker_tap(query, Some(PROVIDER_NOT_FOUND_TOAST))
                    .await;
                return;
            };
            let models = provider_models(&provider);
            let mut updated = state;
            updated.selected_provider = slug.to_owned();
            updated.selected_provider_name = provider_name(&provider);
            updated.model_list = models;
            updated.model_page = 0;
            self.show_model_page(query, updated, 0).await;
            return;
        }
        if let Some(group_id) = data.strip_prefix("mpg:") {
            let Some(group) = hermes_providers::catalog::PROVIDER_GROUPS
                .iter()
                .find(|group| group.id == group_id)
            else {
                self.answer_picker_tap(query, Some(GROUP_NOT_FOUND_TOAST))
                    .await;
                return;
            };
            let mut by_lower = std::collections::HashMap::new();
            for provider in &state.providers {
                let slug = provider_slug(provider);
                if !slug.is_empty() {
                    by_lower
                        .entry(slug.to_ascii_lowercase())
                        .or_insert(provider);
                }
            }
            let members: Vec<&Value> = group
                .members
                .iter()
                .filter_map(|member| by_lower.get(*member).copied())
                .collect();
            if members.is_empty() {
                self.answer_picker_tap(query, Some(GROUP_NOT_FOUND_TOAST))
                    .await;
                return;
            }
            let buttons: Vec<InlineButton> = members
                .iter()
                .map(|provider| provider_button(provider))
                .collect();
            let mut rows = rows_of_two(buttons);
            rows.push(picker_back_cancel_row());
            let keyboard = inline_keyboard(&rows);
            let text = format!(
                "⚙ **Model Configuration**\n\nProvider family: **{}**\n\nSelect a provider:",
                group.label
            );
            self.answer_picker_tap(query, None).await;
            self.edit_picker_message(query, &text, Some(&keyboard))
                .await;
            return;
        }
        if let Some(raw) = data
            .strip_prefix("mm:")
            .or_else(|| data.strip_prefix("mc:"))
        {
            let Ok(index) = raw.parse::<usize>() else {
                self.answer_picker_tap(query, Some(INVALID_SELECTION_TOAST))
                    .await;
                return;
            };
            let Some(model_id) = state.model_list.get(index).cloned() else {
                self.answer_picker_tap(query, Some(INVALID_MODEL_INDEX_TOAST))
                    .await;
                return;
            };
            let Some(callback) = state.on_model_selected.clone() else {
                self.answer_picker_tap(query, Some(EXPIRED_GENERIC_TOAST))
                    .await;
                return;
            };
            let provider_slug_value = state.selected_provider.clone();
            if data.starts_with("mm:") {
                let warning_callback = self
                    .model_warning
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(warning_callback) = warning_callback
                    && let Some(warning) =
                        warning_callback(provider_slug_value.clone(), model_id.clone()).await
                {
                    let keyboard = inline_keyboard(&[
                        vec![InlineButton::new(
                            SWITCH_ANYWAY_LABEL,
                            format!("mc:{index}"),
                        )],
                        picker_back_cancel_row(),
                    ]);
                    let text = format!("⚠ **{}**\n\n{}", warning.title, warning.message);
                    self.model_picker_states()
                        .insert(query.chat_id.clone(), state);
                    self.answer_picker_tap(query, Some(CONFIRM_SELECTION_TOAST))
                        .await;
                    self.edit_picker_message(query, &text, Some(&keyboard))
                        .await;
                    return;
                }
            }
            // Claim the picker before awaiting the switch so a double tap cannot switch twice.
            self.model_picker_states().remove(&query.chat_id);
            let outcome = callback(
                query.chat_id.clone(),
                model_id.clone(),
                provider_slug_value.clone(),
            )
            .await;
            let (text, toast, success) = match outcome {
                Ok(text) => (text, SWITCHED_TOAST, true),
                Err(error) => (
                    format!("Error switching model: {error}"),
                    SWITCH_FAILED_TOAST,
                    false,
                ),
            };
            self.edit_picker_result(query, &text).await;
            self.answer_picker_tap(query, Some(toast)).await;
            self.record_decision(json!({
                "kind": "model_picker",
                "choice": "model",
                "model_id": model_id,
                "provider": provider_slug_value,
                "session_key": state.session_key,
                "chat_id": query.chat_id,
                "user_id": query.user_id,
                "user_name": query.user_name,
                "success": success,
            }));
            return;
        }
        self.answer_picker_tap(query, None).await;
    }

    async fn handle_choice_picker_callback(&self, query: &super::interactions::CallbackQuery) {
        let Some(state) = self.choice_picker_states().get(&query.chat_id).cloned() else {
            self.answer_picker_tap(query, Some(EXPIRED_CHOICE_TOAST))
                .await;
            return;
        };
        if !self.picker_state_belongs_to_message(state.msg_id.as_deref(), query) {
            self.answer_picker_tap(query, Some(EXPIRED_CHOICE_TOAST))
                .await;
            return;
        }
        if self
            .picker_requester_refused(state.requester_id.as_deref(), query)
            .await
        {
            return;
        }
        let raw = query.data.strip_prefix("cp:").unwrap_or("");
        let Ok(index) = raw.parse::<usize>() else {
            self.answer_picker_tap(query, Some(INVALID_SELECTION_TOAST))
                .await;
            return;
        };
        let Some(choice) = state.choices.get(index).cloned() else {
            self.answer_picker_tap(query, Some(INVALID_SELECTION_TOAST))
                .await;
            return;
        };
        let Some(callback) = state.on_choice_selected.clone() else {
            self.answer_picker_tap(query, Some(EXPIRED_GENERIC_TOAST))
                .await;
            return;
        };
        let value = choice
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let label = choice
            .get("label")
            .and_then(Value::as_str)
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(&value)
            .to_owned();
        self.choice_picker_states().remove(&query.chat_id);
        let outcome = callback(query.chat_id.clone(), value.clone()).await;
        let (text, success) = match outcome {
            Ok(text) => (text, true),
            Err(error) => (format!("Error applying selection: {error}"), false),
        };
        self.edit_picker_result(query, &text).await;
        self.answer_picker_tap(query, None).await;
        self.record_decision(json!({
            "kind": "choice_picker",
            "choice": value,
            "label": label,
            "session_key": state.session_key,
            "chat_id": query.chat_id,
            "user_id": query.user_id,
            "user_name": query.user_name,
            "success": success,
        }));
    }
}
