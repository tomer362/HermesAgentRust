//! Telegram inline command picker (`@botname <query>`), ported from
//! `plugins/platforms/telegram/inline_picker.py`.
//!
//! The BotCommand menu is capped, so inline mode exposes every dispatchable command/skill: the
//! first token ranks the catalog (prefix > name substring > description), the remainder becomes
//! the command argument, and results come 50 per page. Inline queries arrive from any chat, so
//! unauthorized senders always receive an empty answer and the catalog is never leaked.

use serde_json::{Value, json};

use super::TelegramPlatform;
use crate::authz::is_authorized_with_config;
use crate::platform::{ChatType, PlatformId, SessionSource};

/// Telegram hard limit: max 50 results per `answerInlineQuery` call.
pub const PAGE_SIZE: usize = 50;
/// Results depend on caller auth + installed skills: never share across users, keep short.
pub const CACHE_TIME_SECONDS: u64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineCommand {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineResult {
    pub id: String,
    pub title: String,
    pub description: String,
    pub message_text: String,
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn normalize_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('-', "_")
}

/// Rank `catalog` against `term`: prefix > name-substring > description. Empty term returns the
/// full catalog in collection order (the browse view).
pub fn filter_catalog(catalog: &[InlineCommand], term: &str) -> Vec<InlineCommand> {
    let raw = term.trim().to_ascii_lowercase();
    let term = raw.strip_prefix('/').unwrap_or(&raw).trim();
    if term.is_empty() {
        return catalog.to_vec();
    }
    let normalized_term = term.replace('-', "_");
    let mut prefix = Vec::new();
    let mut name_sub = Vec::new();
    let mut desc_sub = Vec::new();
    for item in catalog {
        let normalized_name = normalize_name(&item.name);
        if normalized_name.starts_with(&normalized_term) {
            prefix.push(item.clone());
        } else if normalized_name.contains(&normalized_term) {
            name_sub.push(item.clone());
        } else if item.description.to_ascii_lowercase().contains(term) {
            desc_sub.push(item.clone());
        }
    }
    prefix.extend(name_sub);
    prefix.extend(desc_sub);
    prefix
}

/// One page of inline results for `query`. Negative or malformed offsets (client-controlled) fall
/// back to the first page rather than slicing from the tail.
pub fn build_inline_results(
    catalog: &[InlineCommand],
    query: &str,
    offset: &str,
    page_size: usize,
) -> (Vec<InlineResult>, String) {
    let page_size = page_size.max(1);
    let trimmed = query.trim();
    let (term, args) = match trimmed.split_once(char::is_whitespace) {
        Some((term, rest)) => (term, rest.trim()),
        None => (trimmed, ""),
    };
    let matches = filter_catalog(catalog, term);
    let offset_trimmed = offset.trim();
    let start = if offset_trimmed.is_empty() || offset_trimmed.starts_with('-') {
        0
    } else {
        offset_trimmed.parse::<usize>().unwrap_or(0)
    };
    let next_offset = if matches.len() > start.saturating_add(page_size) {
        (start + page_size).to_string()
    } else {
        String::new()
    };
    let results = matches
        .iter()
        .skip(start)
        .take(page_size)
        .map(|item| {
            let message_text = if args.is_empty() {
                format!("/{}", item.name)
            } else {
                format!("/{} {args}", item.name)
            };
            InlineResult {
                id: truncate_chars(&format!("{start}:{}", item.name), 64),
                title: format!("/{}", item.name),
                description: truncate_chars(&item.description, 100),
                message_text: truncate_chars(&message_text, 4096),
            }
        })
        .collect();
    (results, next_offset)
}

fn inline_result_json(result: &InlineResult) -> Value {
    json!({
        "type": "article",
        "id": result.id,
        "title": result.title,
        "description": result.description,
        "input_message_content": {"message_text": result.message_text},
    })
}

impl TelegramPlatform {
    pub(super) fn inline_catalog(&self) -> Vec<InlineCommand> {
        let injected = self
            .inline_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !injected.is_empty() {
            return injected;
        }
        self.built_menu_commands()
            .into_iter()
            .map(|command| InlineCommand {
                name: command.command,
                description: command.description,
            })
            .collect()
    }

    fn inline_user_authorized(&self, user_id: &str, user_name: Option<&str>) -> bool {
        let user_id = user_id.trim();
        if user_id.is_empty() {
            return false;
        }
        self.refresh_live_config();
        let mut source = SessionSource::new(PlatformId::new("telegram"), user_id);
        source.chat_type = ChatType::Dm;
        source.user_id = Some(user_id.to_owned());
        source.user_name = user_name.map(str::to_owned);
        let pairing = self.pairing_store();
        is_authorized_with_config(
            &source,
            &super::authz_names(),
            pairing.as_ref(),
            &|name| self.env_for_authz(name),
            self.live_authz_config().as_ref(),
        )
    }

    /// Answer one `inline_query` update. Inline queries come from any chat, so authorization is
    /// checked per sender and denied/missing senders receive an empty personal answer.
    pub(super) async fn handle_inline_query(&self, update: &Value) {
        let Some(query) = update.get("inline_query").filter(|value| value.is_object()) else {
            return;
        };
        let Some(id) = query
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let text = query.get("query").and_then(Value::as_str).unwrap_or("");
        let offset = query.get("offset").and_then(Value::as_str).unwrap_or("");
        let user = query.get("from");
        let user_id = user
            .and_then(|user| super::id_text(user.get("id")))
            .unwrap_or_default();
        let user_name = user.and_then(|user| {
            user.get("username")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    let first = user.get("first_name").and_then(Value::as_str)?;
                    let last = user.get("last_name").and_then(Value::as_str);
                    Some(last.map_or_else(|| first.to_owned(), |last| format!("{first} {last}")))
                })
        });
        let mut body = json!({
            "inline_query_id": id,
            "cache_time": CACHE_TIME_SECONDS,
            "is_personal": true,
        });
        if !self.inline_user_authorized(&user_id, user_name.as_deref()) {
            body["results"] = json!([]);
        } else {
            let catalog = self.inline_catalog();
            let (results, next_offset) = build_inline_results(&catalog, text, offset, PAGE_SIZE);
            body["results"] = Value::Array(results.iter().map(inline_result_json).collect());
            body["next_offset"] = json!(next_offset);
        }
        if let Err(error) = self
            .call(
                "answerInlineQuery",
                &body,
                std::time::Duration::from_secs(15),
            )
            .await
        {
            // Best-effort: an inline answer failure must never break update dispatch.
            eprintln!(
                "[telegram] answerInlineQuery failed: {}",
                super::redact(&error.to_string(), self.token())
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Vec<InlineCommand> {
        vec![
            InlineCommand {
                name: "help".into(),
                description: "Show available commands".into(),
            },
            InlineCommand {
                name: "plan".into(),
                description: "Write a markdown implementation plan".into(),
            },
            InlineCommand {
                name: "plugin_tools".into(),
                description: "List plugin tools".into(),
            },
            InlineCommand {
                name: "songsee".into(),
                description: "Audio spectrograms and planning aids".into(),
            },
        ]
    }

    #[test]
    fn filter_ranks_prefix_then_name_then_description() {
        let items = catalog();
        assert_eq!(filter_catalog(&items, ""), items);
        let names: Vec<String> = filter_catalog(&items, "/plan")
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names[0], "plan");
        assert!(names.contains(&"songsee".to_owned()));
        let hyphen = vec![InlineCommand {
            name: "gif_search".into(),
            description: "Find GIFs".into(),
        }];
        assert_eq!(filter_catalog(&hyphen, "gif-se")[0].name, "gif_search");
        assert!(filter_catalog(&items, "zzzznope").is_empty());
    }

    #[test]
    fn builds_pages_offsets_and_carries_arguments() {
        let items: Vec<InlineCommand> = (0..PAGE_SIZE + 10)
            .map(|index| InlineCommand {
                name: format!("cmd-{index:03}"),
                description: format!("desc {index}"),
            })
            .collect();
        let (first, next) = build_inline_results(&items, "", "", PAGE_SIZE);
        assert_eq!(first.len(), PAGE_SIZE);
        assert_eq!(next, PAGE_SIZE.to_string());
        let (last, next) = build_inline_results(&items, "", &next, PAGE_SIZE);
        assert_eq!(last.len(), 10);
        assert_eq!(next, "");

        let args = vec![InlineCommand {
            name: "plan".into(),
            description: "Plan mode".into(),
        }];
        let (results, _) = build_inline_results(&args, "plan migrate auth to OIDC", "", PAGE_SIZE);
        assert_eq!(results[0].title, "/plan");
        assert_eq!(results[0].message_text, "/plan migrate auth to OIDC");
        let (bare, _) = build_inline_results(&args, "plan", "", PAGE_SIZE);
        assert_eq!(bare[0].message_text, "/plan");
    }

    #[test]
    fn negative_and_malformed_offsets_start_at_first_page() {
        let items: Vec<InlineCommand> = (0..120)
            .map(|index| InlineCommand {
                name: format!("cmd{index:03}"),
                description: format!("command {index}"),
            })
            .collect();
        let (expected, expected_next) = build_inline_results(&items, "cmd", "0", PAGE_SIZE);
        for offset in ["-5", "-1", "abc", "3.5", "--5", "  "] {
            let (results, next) = build_inline_results(&items, "cmd", offset, PAGE_SIZE);
            assert_eq!(results, expected, "offset {offset}");
            assert_eq!(next, expected_next, "offset {offset}");
        }
        let (past, next) = build_inline_results(&items, "cmd", "99999", PAGE_SIZE);
        assert!(past.is_empty());
        assert_eq!(next, "");
    }

    #[test]
    fn result_ids_are_unique_across_pages() {
        let items: Vec<InlineCommand> = (0..PAGE_SIZE * 2)
            .map(|index| InlineCommand {
                name: format!("cmd{index:03}"),
                description: String::new(),
            })
            .collect();
        let (page1, off) = build_inline_results(&items, "", "", PAGE_SIZE);
        let (page2, _) = build_inline_results(&items, "", &off, PAGE_SIZE);
        let ids: std::collections::HashSet<String> = page1
            .iter()
            .chain(page2.iter())
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(ids.len(), PAGE_SIZE * 2);
    }
}
