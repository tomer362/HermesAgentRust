//! ACP `elicitation/create` clarify bridge (upstream `acp_adapter/elicitation.py`).
//!
//! Clients that advertise `elicitation.form` receive canonical clarify questions as a form
//! request; other clients (and legacy capability shapes) keep the permission-card fallback in
//! `server::ask_clarify`.

use serde_json::{Value, json};

use hermes_tools::clarify::ClarifyQuestion;

pub const ELICITATION_METHOD: &str = "elicitation/create";

/// Whether raw `initialize` params advertise form elicitation (`clientCapabilities` or the
/// v2 `capabilities` alias).
pub fn client_supports_form_elicitation(initialize_params: &Value) -> bool {
    for key in ["clientCapabilities", "capabilities"] {
        let Some(capabilities) = initialize_params.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(elicitation) = capabilities.get("elicitation").and_then(Value::as_object) else {
            continue;
        };
        if elicitation.get("form").is_some_and(|form| !form.is_null()) {
            return true;
        }
    }
    false
}

/// Parse the declare-time capability object stored from `initialize`.
pub fn capabilities_support_form_elicitation(
    capabilities: Option<&serde_json::Map<String, Value>>,
) -> bool {
    let Some(capabilities) = capabilities else {
        return false;
    };
    capabilities
        .get("elicitation")
        .and_then(Value::as_object)
        .and_then(|elicitation| elicitation.get("form"))
        .is_some_and(|form| !form.is_null())
}

/// Build `elicitation/create` params for one clarify question.
pub fn build_clarify_elicitation(session_id: &str, question: &ClarifyQuestion) -> Value {
    let choices: Vec<String> = question
        .choices_offered
        .clone()
        .or_else(|| {
            question.choices.as_ref().map(|choices| {
                choices
                    .iter()
                    .map(|choice| {
                        choice
                            .strip_suffix(" (Recommended)")
                            .unwrap_or(choice)
                            .trim()
                            .to_owned()
                    })
                    .collect()
            })
        })
        .unwrap_or_default();
    let answer_schema = if choices.is_empty() {
        json!({"type": "string"})
    } else if question.multi_select {
        json!({"type": "array", "items": {"type": "string", "enum": choices}})
    } else {
        json!({"type": "string", "enum": choices})
    };
    let requested_schema = json!({
        "type": "object",
        "properties": { "answer": answer_schema },
        "required": ["answer"],
    });
    json!({
        "sessionId": session_id,
        "mode": "form",
        "message": question.question,
        "requestedSchema": requested_schema,
    })
}

/// Parse an `elicitation/create` result.
///
/// `None` is not a valid elicitation response; `Some(None)` is a skip/decline/cancel; an accepted
/// answer is returned as a string (multi-select arrays as a JSON array string, matching
/// upstream `elicited_answer`).
pub fn parse_elicitation_response(response: &Value) -> Option<Option<String>> {
    let action = response.get("action").and_then(Value::as_str)?;
    match action {
        "accept" => {
            let answer = response.get("content")?.get("answer")?;
            match answer {
                Value::String(text) => Some(Some(text.clone())),
                Value::Array(items) => {
                    let mut strings = Vec::with_capacity(items.len());
                    for item in items {
                        strings.push(item.as_str()?.to_owned());
                    }
                    Some(Some(
                        serde_json::to_string(&strings).unwrap_or_else(|_| "[]".to_owned()),
                    ))
                }
                _ => None,
            }
        }
        "decline" | "cancel" => Some(Some(String::new())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_v1_and_v2_form_capabilities_and_rejects_other_shapes() {
        assert!(client_supports_form_elicitation(&json!({
            "clientCapabilities": {"elicitation": {"form": {}}}
        })));
        assert!(client_supports_form_elicitation(&json!({
            "capabilities": {"elicitation": {"form": {}}}
        })));
        assert!(!client_supports_form_elicitation(&json!({
            "clientCapabilities": {"elicitation": {"form": null}}
        })));
        assert!(!client_supports_form_elicitation(&json!({
            "clientCapabilities": {"fs": {"readTextFile": true}}
        })));
    }

    #[test]
    fn builds_choice_and_free_text_schemas_and_parses_answers() {
        let question = ClarifyQuestion {
            qid: "q0".to_owned(),
            question: "Pick one".to_owned(),
            choices: Some(vec!["Alpha (Recommended)".to_owned(), "Beta".to_owned()]),
            choices_offered: Some(vec!["Alpha".to_owned(), "Beta".to_owned()]),
            multi_select: false,
        };
        let params = build_clarify_elicitation("s1", &question);
        assert_eq!(params["mode"], "form");
        assert_eq!(
            params["requestedSchema"]["properties"]["answer"]["enum"],
            json!(["Alpha", "Beta"])
        );
        assert!(
            parse_elicitation_response(
                &json!({"action": "accept", "content": {"answer": "Alpha"}})
            )
            .unwrap()
            .unwrap()
                == "Alpha"
        );
        assert!(
            parse_elicitation_response(&json!({"action": "decline"}))
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert!(parse_elicitation_response(&json!({"action": "bogus"})).is_none());
    }
}
