//! Readable, distinguishable button labels for the Telegram `/model` picker.
//!
//! Ports `plugins/platforms/telegram/telegram_picker_labels.py`: the shared namespace is stripped
//! when a catalog is wider than the phone budget, over-budget names lose their middle (keeping the
//! family head and distinguishing tail), look-alike ids are re-shortened around their differing
//! span, and an ordinal is the last resort so two buttons never read the same while selecting
//! different models.

use std::collections::HashMap;

/// Budget for a full-width Telegram inline button label before the client ellipsizes it.
pub const MODEL_LABEL_BUDGET: usize = 44;

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn take_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn tail_chars(text: &str, count: usize) -> String {
    let total = char_len(text);
    text.chars().skip(total.saturating_sub(count)).collect()
}

fn slice_chars(text: &str, start: usize, count: usize) -> String {
    text.chars().skip(start).take(count).collect()
}

fn common_prefix_len(left: &str, right: &str) -> usize {
    left.chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .count()
}

/// The namespace every id shares (`global.anthropic.` / `ri.language-model-service..`), cut after
/// a dot so no label starts mid-word. Only when some id is over budget (short catalogs keep their
/// names) and computed over the whole list so labels stay stable across pages.
pub fn shared_label_prefix(model_ids: &[String]) -> String {
    if model_ids.len() < 2
        || model_ids.iter().map(|id| char_len(id)).max().unwrap_or(0) <= MODEL_LABEL_BUDGET
    {
        return String::new();
    }
    let first = model_ids.first().map(String::as_str).unwrap_or("");
    let mut common: Vec<char> = first.chars().collect();
    for model_id in &model_ids[1..] {
        let prefix = common_prefix_len(&common.iter().collect::<String>(), model_id);
        common.truncate(prefix);
        if common.is_empty() {
            break;
        }
    }
    let cut = common
        .iter()
        .enumerate()
        .filter(|(_, ch)| **ch == '.')
        .map(|(index, _)| index + 1)
        .max()
        .unwrap_or(0);
    if cut == 0 {
        return String::new();
    }
    let prefix: String = common[..cut].iter().collect();
    if model_ids.iter().all(|id| char_len(id) > cut) {
        prefix
    } else {
        String::new()
    }
}

fn strip_model_id(model_id: &str, prefix: &str) -> String {
    let short = if !prefix.is_empty() && model_id.starts_with(prefix) {
        &model_id[prefix.len()..]
    } else {
        model_id
    };
    short.rsplit('/').next().unwrap_or(short).to_owned()
}

fn with_suffix(short: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        short.to_owned()
    } else {
        format!("{short} · {suffix}")
    }
}

fn room_for(suffix: &str) -> usize {
    let used = char_len(suffix) + if suffix.is_empty() { 0 } else { 3 };
    MODEL_LABEL_BUDGET.saturating_sub(used)
}

/// `model_id` without the shared namespace; over budget, the middle goes so the distinguishing
/// tail (family, version, date) stays visible.
pub fn model_button_label(model_id: &str, prefix: &str, suffix: &str) -> String {
    let short = strip_model_id(model_id, prefix);
    let room = room_for(suffix);
    let short = if char_len(&short) > room {
        let head = (room / 3).max(4).min(room);
        let tail = room.saturating_sub(head + 1);
        if tail == 0 {
            format!("{}…", take_chars(&short, head))
        } else {
            format!("{}…{}", take_chars(&short, head), tail_chars(&short, tail))
        }
    } else {
        short
    };
    with_suffix(&short, suffix)
}

fn around_difference(name: &str, others: &[&str], room: usize) -> String {
    let length = char_len(name);
    if length <= room {
        return name.to_owned();
    }
    if room == 0 {
        return String::new();
    }
    let diff = others
        .iter()
        .map(|other| common_prefix_len(name, other))
        .max()
        .unwrap_or(0);
    if diff < room.saturating_sub(4) {
        return format!("{}…", take_chars(name, room.saturating_sub(1)));
    }
    let head = (room / 4).max(4).min(room);
    let start = diff.saturating_sub(4).max(head + 1);
    let body_room = room.saturating_sub(head + 1);
    let mut body = slice_chars(name, start, body_room);
    if start + char_len(&body) < length {
        if char_len(&body) > 0 {
            body = format!("{}…", take_chars(&body, char_len(&body).saturating_sub(1)));
        } else {
            body = "…".to_owned();
        }
    }
    format!("{}…{}", take_chars(name, head), body)
}

fn clashing_groups(labels: &[String]) -> Vec<Vec<usize>> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, label) in labels.iter().enumerate() {
        groups
            .entry(label.clone())
            .or_insert_with(|| {
                order.push(label.clone());
                Vec::new()
            })
            .push(index);
    }
    order
        .into_iter()
        .filter_map(|label| groups.remove(&label))
        .filter(|indices| indices.len() > 1)
        .collect()
}

/// Labels for the whole catalog (stable across pages), unique within it.
pub fn model_button_labels(
    model_ids: &[String],
    suffix_for: &dyn Fn(&str) -> String,
) -> Vec<String> {
    let prefix = shared_label_prefix(model_ids);
    let suffixes: Vec<String> = model_ids.iter().map(|id| suffix_for(id)).collect();
    let mut labels: Vec<String> = model_ids
        .iter()
        .zip(suffixes.iter())
        .map(|(model_id, suffix)| model_button_label(model_id, &prefix, suffix))
        .collect();
    // Clashes resolve on full ids: `org/` can be all that differs. Compare names without the plan
    // word: `a…tail · Large` beside `a…tail` is still ambiguous.
    let bare: Vec<String> = model_ids
        .iter()
        .map(|model_id| model_button_label(model_id, &prefix, ""))
        .collect();
    for group in clashing_groups(&bare) {
        for &index in &group {
            let others: Vec<&str> = group
                .iter()
                .filter(|other| model_ids[**other] != model_ids[index])
                .map(|other| model_ids[*other].as_str())
                .collect();
            let others = if others.is_empty() { vec![""] } else { others };
            labels[index] = with_suffix(
                &around_difference(&model_ids[index], &others, room_for(&suffixes[index])),
                &suffixes[index],
            );
        }
    }
    for group in clashing_groups(&labels) {
        for &index in &group {
            let tag = format!(" #{}", index + 1);
            let room = room_for(&suffixes[index]).saturating_sub(char_len(&tag));
            labels[index] = with_suffix(
                &format!("{}{tag}", around_difference(&model_ids[index], &[""], room)),
                &suffixes[index],
            );
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_shared_namespace_only_when_over_budget() {
        let short = vec!["gpt-5.1".to_owned(), "gpt-5.2".to_owned()];
        assert!(shared_label_prefix(&short).is_empty());
        assert_eq!(
            model_button_labels(&short, &|_| String::new()),
            vec!["gpt-5.1", "gpt-5.2"]
        );

        let ids = vec![
            "global.anthropic.claude-opus-4-5-20251101-v1:0".to_owned(),
            "global.anthropic.claude-sonnet-4-5-20250929-v1:0".to_owned(),
            "global.anthropic.claude-haiku-4-5-20251001-v1:0".to_owned(),
        ];
        let labels = model_button_labels(&ids, &|_| String::new());
        assert_eq!(
            labels,
            vec![
                "claude-opus-4-5-20251101-v1:0",
                "claude-sonnet-4-5-20250929-v1:0",
                "claude-haiku-4-5-20251001-v1:0",
            ]
        );
    }

    #[test]
    fn over_budget_keeps_head_and_tail_with_plan_word() {
        let ns = "ri.language-model-service..";
        let ids = vec![
            format!("{ns}claude-4-5-sonnet-extended-thinking-20250929"),
            format!("{ns}claude-4-5-opus-extended-thinking-20251101"),
        ];
        let labels = model_button_labels(&ids, &|id| {
            if id.contains("sonnet") {
                "Large".to_owned()
            } else {
                String::new()
            }
        });
        assert_eq!(labels.len(), 2);
        assert_ne!(labels[0], labels[1]);
        assert!(labels.iter().all(|l| char_len(l) <= MODEL_LABEL_BUDGET));
        assert!(labels[0].starts_with("claude-4-5-s"));
        assert!(labels[0].ends_with("-20250929 · Large"));
        assert!(labels[1].starts_with("claude-4-5-o"));
        assert!(labels[1].ends_with("-20251101"));
        assert!(labels[0].contains('…'));
    }

    #[test]
    fn look_alike_ids_keep_org_and_stay_unique() {
        let ids = vec![
            "meta-llama/llama-3.1-8b-instruct".to_owned(),
            "nousresearch/llama-3.1-8b-instruct".to_owned(),
            "openai/gpt-5".to_owned(),
        ];
        for suffix in [String::new(), "Large".to_owned()] {
            let labels = model_button_labels(&ids, &|id| {
                if id.starts_with("meta") {
                    suffix.clone()
                } else {
                    String::new()
                }
            });
            assert!(labels[0].starts_with("meta-llama/"), "{labels:?}");
            assert!(labels[1].starts_with("nousresearch/"), "{labels:?}");
            assert_eq!(labels[2], "gpt-5");
        }

        let tail = "-70b-instruct-awq-quantized-production-20261101";
        let ids = vec![
            format!("custom-llama-3-1{tail}"),
            format!("custom-llama-3-2{tail}"),
            "custom-llama-3-1-70b-chat-distilled-reasoning-awq-quantized-production-20261101"
                .to_owned(),
            "custom-llama-3-1-70b-chat-distilled-reasoner-awq-quantized-production-20261101"
                .to_owned(),
        ];
        let labels = model_button_labels(&ids, &|id| {
            if id == ids[0] {
                "Large".to_owned()
            } else {
                String::new()
            }
        });
        assert_eq!(
            labels
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            ids.len(),
            "{labels:?}"
        );
        assert!(labels.iter().all(|l| char_len(l) <= MODEL_LABEL_BUDGET));
        assert!(labels[0].contains("3-1") && labels[1].contains("3-2"));
        assert!(labels[0].ends_with(" · Large"));
    }
}
