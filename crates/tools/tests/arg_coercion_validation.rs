#![forbid(unsafe_code)]

use hermes_contracts::ToolCall;
use hermes_runtime::{ToolDispatcher, ToolPreparation};
use hermes_tools::arg_coercion::{
    coerce_args_with_schema, coerce_boolean, coerce_number, coerce_value,
    normalize_json_strings_for_schema, schema_accepts_kind,
};
use hermes_tools::arg_validation::validate_against_schema;
use hermes_tools::tool_names::{invalid_tool_name_error, suggest_tool_name};
use hermes_tools::workspace::Workspace;
use hermes_tools::{Tools, Toolset};
use serde_json::{Value, json};
use tempfile::TempDir;

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

async fn invoke(tools: &Tools, name: &str, arguments: Value) -> Value {
    let raw = tools
        .invoke(&call("c", name, arguments), &[])
        .await
        .unwrap();
    serde_json::from_str(&raw).unwrap_or_else(|_| json!({"raw": raw}))
}

fn workspace_tools() -> (TempDir, Tools) {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let project = dir.path().join("project");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "alpha\nneedle\n").unwrap();
    std::fs::write(project.join("b.txt"), "beta\nneedle\n").unwrap();
    let state = dir.path().join("state");
    let workspace = Workspace::open(&project, &state).unwrap();
    let tools = Tools::new(
        false,
        &[Toolset::FILE, Toolset::TODO],
        Some(workspace),
        &profile,
    );
    (dir, tools)
}

#[test]
fn scalar_and_container_coercion_helpers() {
    assert_eq!(coerce_number("42", true), json!(42));
    assert_eq!(coerce_number("-7", true), json!(-7));
    assert_eq!(coerce_number("42.0", true), json!(42));
    assert_eq!(coerce_number("2.75", true), json!("2.75"));
    assert_eq!(coerce_number("2.75", false), json!(2.75));
    assert_eq!(coerce_number("not-a-number", false), json!("not-a-number"));
    assert_eq!(coerce_number("NaN", false), json!("NaN"));
    assert_eq!(coerce_number("inf", false), json!("inf"));

    assert_eq!(coerce_boolean("true"), json!(true));
    assert_eq!(coerce_boolean("FALSE"), json!(false));
    assert_eq!(coerce_boolean("1"), json!("1"));
    assert_eq!(coerce_boolean("0"), json!("0"));
    assert_eq!(coerce_value("5", &json!("integer"), None), json!(5));
    assert_eq!(
        coerce_value("[\"a\", \"b\"]", &json!("array"), None),
        json!(["a", "b"])
    );
    assert_eq!(
        coerce_value(
            "null",
            &json!(["integer", "null"]),
            Some(&json!({"type": ["integer", "null"]}))
        ),
        Value::Null
    );
}

#[test]
fn schema_guided_nested_and_ref_coercion_matches_upstream() {
    let schema = json!({
        "type": "object",
        "$defs": {
            "Address": {
                "type": "object",
                "properties": {
                    "street": {"type": "string"},
                    "zip": {"type": "string"}
                }
            },
            "Count": {"type": "integer"},
            "Flag": {"type": "boolean"},
            "My Type": {"type": "integer"}
        },
        "properties": {
            "limit": {"type": "integer"},
            "enabled": {"type": "boolean"},
            "items": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "content": {"type": "string"}
                    }
                }
            },
            "address": {"$ref": "#/$defs/Address"},
            "count": {"$ref": "#/$defs/Count"},
            "verbose": {"$ref": "#/$defs/Flag", "description": "keyword beside $ref"},
            "page": {"$ref": "#/$defs/My%20Type"},
            "nullable": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
            "string_json": {"type": "string"}
        }
    });
    let result = coerce_args_with_schema(
        &json!({
            "limit": "10",
            "enabled": "TRUE",
            "items": ["{\"id\": \"1\", \"content\": \"keep\"}"],
            "address": "{\"street\": \"Alpha Ave\", \"zip\": \"A-001\"}",
            "count": "5",
            "verbose": "false",
            "page": "3",
            "nullable": "null",
            "string_json": "{\"not\": \"parsed\"}"
        }),
        &schema,
    );
    assert_eq!(result["limit"], json!(10));
    assert_eq!(result["enabled"], json!(true));
    assert_eq!(result["items"], json!([{"id": "1", "content": "keep"}]));
    assert_eq!(
        result["address"],
        json!({"street": "Alpha Ave", "zip": "A-001"})
    );
    assert_eq!(result["count"], json!(5));
    assert_eq!(result["verbose"], json!(false));
    assert_eq!(result["page"], json!(3));
    assert_eq!(result["nullable"], Value::Null);
    assert_eq!(result["string_json"], json!("{\"not\": \"parsed\"}"));

    // Bare scalar for an array schema is wrapped in one element (strings parsed first if JSON array).
    let bare = coerce_args_with_schema(
        &json!({"tags": "one", "json_array": "[1, 2]", "nullable": "null"}),
        &json!({
            "type": "object",
            "properties": {
                "tags": {"type": "array", "items": {"type": "string"}},
                "json_array": {"type": "array", "items": {"type": "integer"}},
                "nullable": {"type": "array", "items": {"type": "string"}}
            }
        }),
    );
    assert_eq!(bare["tags"], json!(["one"]));
    assert_eq!(bare["json_array"], json!([1, 2]));
    assert_eq!(bare["nullable"], json!(["null"]));
    let nullable_array = coerce_args_with_schema(
        &json!({"nullable": "null"}),
        &json!({
            "type": "object",
            "properties": {"nullable": {"type": ["array", "null"], "items": {"type": "string"}}}
        }),
    );
    assert_eq!(nullable_array["nullable"], Value::Null);

    // Malformed local pointer escapes leave the raw string untouched.
    let malformed = json!({
        "type": "object",
        "properties": {"count": {"$ref": "#/$defs/a~2b"}},
        "$defs": {"a~2b": {"type": "integer"}}
    });
    assert_eq!(
        coerce_args_with_schema(&json!({"count": "5"}), &malformed),
        json!({"count": "5"})
    );
    // External and cyclic refs stay unresolved.
    for ref_value in [
        json!({"$ref": "https://example.com/address.json"}),
        json!({"$ref": "#/$defs/Address"}),
    ] {
        let schema = json!({
            "type": "object",
            "$defs": {"Address": {"$ref": "#/$defs/Address"}},
            "properties": {"address": ref_value}
        });
        assert_eq!(
            coerce_args_with_schema(&json!({"address": "{\"street\": \"x\"}"}), &schema),
            json!({"address": "{\"street\": \"x\"}"})
        );
    }
    assert!(schema_accepts_kind(
        &json!({"type": "array"}),
        "array",
        None
    ));
    assert!(!schema_accepts_kind(
        &json!({"type": "string"}),
        "array",
        None
    ));
    assert_eq!(
        normalize_json_strings_for_schema(
            &json!(["{ \"a\": 1 }"]),
            &json!({"type": "array", "items": {"type": "object"}}),
            &json!({"type": "array", "items": {"type": "object"}})
        ),
        json!([{"a": 1}])
    );
    // Recursive union keeps non-cyclic alternatives.
    for union_key in ["anyOf", "oneOf", "allOf"] {
        let mut defs = serde_json::Map::new();
        defs.insert(
            "Node".to_owned(),
            json!({union_key: [{"$ref": "#/$defs/Node"}, {"type": "object"}]}),
        );
        let root = json!({"$defs": Value::Object(defs), "type": "array", "items": {"$ref": "#/$defs/Node"}});
        let node = &root["$defs"]["Node"];
        assert!(!schema_accepts_kind(node, "array", Some(&root)));
        assert_eq!(
            normalize_json_strings_for_schema(
                &json!(["{\"street\": \"Alpha Ave\"}"]),
                &root,
                &root
            ),
            json!([{"street": "Alpha Ave"}])
        );
    }
}

#[tokio::test]
async fn dispatcher_applies_coercion_missing_required_unknown_warning_and_closed_refusal() {
    let (_dir, tools) = workspace_tools();

    // "1" is coerced to an integer before search_files reads `limit` (otherwise it would default to 50).
    let limited = invoke(
        &tools,
        "search_files",
        json!({"pattern": "*.txt", "target": "files", "limit": "1"}),
    )
    .await;
    assert_eq!(limited["total_count"], 2, "{limited}");
    assert_eq!(limited["files"].as_array().unwrap().len(), 1, "{limited}");

    // Nested todo items emitted as JSON strings are parsed before the handler.
    let todos = invoke(
        &tools,
        "todo_list",
        json!({"todos": ["{\"id\":\"1\",\"content\":\"x\",\"status\":\"pending\"}"]}),
    )
    .await;
    assert_eq!(todos["todos"][0]["id"], "1", "{todos}");
    assert_eq!(todos["todos"][0]["content"], "x");

    // Missing required argument is refused before the handler runs.
    let blocked = tools
        .prepare(&call("r", "read_file", json!({"offset": 3})))
        .unwrap();
    let ToolPreparation::Blocked(reason) = blocked else {
        panic!("missing path must be blocked");
    };
    assert!(reason.contains("path"), "{reason}");
    assert!(reason.contains("NOT invoked"), "{reason}");
    assert!(reason.contains("Valid parameters"), "{reason}");
    let refused = invoke(&tools, "read_file", json!({"offset": 3})).await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("missing required"),
        "{refused}"
    );
    assert!(refused["error"].as_str().unwrap().contains("NOT invoked"));

    // search_files allows a files listing with no pattern (handler self-checks the required key).
    let listing = invoke(&tools, "search_files", json!({"target": "files"})).await;
    assert!(
        listing["files"].is_array() || listing.get("error").is_none(),
        "{listing}"
    );

    // Unknown argument on a built-in reaches the handler and is flagged in `_warning`.
    let flagged = invoke(&tools, "todo_list", json!({"todos": [], "sesion_id": "x"})).await;
    assert!(
        flagged["_warning"].as_str().unwrap().contains("sesion_id"),
        "{flagged}"
    );
    assert!(
        flagged["_warning"]
            .as_str()
            .unwrap()
            .contains("Valid parameters"),
        "{flagged}"
    );

    // A closed third-party-style schema refuses unknown keys before running.
    let fixture = tempfile::tempdir().unwrap();
    let fixture_tools = Tools::new(true, &[], None, fixture.path());
    let refused = invoke(
        &fixture_tools,
        "fixture_echo",
        json!({"text": "hi", "arguments": {"text": "hi"}}),
    )
    .await;
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("not a parameter of fixture_echo"),
        "{refused}"
    );
    assert!(
        refused["error"].as_str().unwrap().contains("Do not wrap"),
        "{refused}"
    );
    let blocked = fixture_tools
        .prepare(&call(
            "f",
            "fixture_echo",
            json!({"text": "hi", "extra": 1}),
        ))
        .unwrap();
    let ToolPreparation::Blocked(reason) = blocked else {
        panic!("closed schema must block unknown key");
    };
    assert!(reason.contains("extra") && reason.contains("Valid parameters: text"));
    // A valid echo still works.
    assert_eq!(
        invoke(&fixture_tools, "fixture_echo", json!({"text": "ok"})).await["raw"],
        "ok"
    );
}

#[test]
fn bounded_schema_validator_reports_friendly_paths_and_constraints() {
    let schema = json!({
        "type": "object",
        "required": ["count", "mode"],
        "additionalProperties": false,
        "properties": {
            "count": {"type": "integer", "minimum": 1},
            "mode": {"type": "string", "enum": ["fast", "slow"]},
            "items": {"type": "array", "items": {"type": "string"}, "maxItems": 1}
        }
    });
    assert_eq!(
        validate_against_schema(&schema, &schema, &json!({"count": 1}), "arguments")
            .unwrap_err()
            .constraint,
        "required"
    );
    let wrong_type = validate_against_schema(
        &schema,
        &schema,
        &json!({"count": 1, "mode": "fast", "items": ["a", "b"]}),
        "arguments",
    )
    .unwrap_err();
    assert_eq!(wrong_type.constraint, "maxItems");
    assert_eq!(wrong_type.path, "arguments.items");
    let enum_error = validate_against_schema(
        &schema,
        &schema,
        &json!({"count": 1, "mode": "warp"}),
        "arguments",
    )
    .unwrap_err();
    assert_eq!(enum_error.constraint, "enum");
    let extra = validate_against_schema(
        &schema,
        &schema,
        &json!({"count": 1, "mode": "fast", "extra": true}),
        "arguments",
    )
    .unwrap_err();
    assert_eq!(extra.constraint, "additionalProperties");
    assert!(extra.message.contains("extra"));
    assert_eq!(
        validate_against_schema(
            &schema,
            &schema,
            &json!({"count": 1, "mode": "fast"}),
            "arguments"
        ),
        Ok(())
    );
}

#[tokio::test]
async fn dispatcher_unknown_tool_errors_offer_one_fuzzy_suggestion() {
    let dir = tempfile::tempdir().unwrap();
    let tools = Tools::new(false, &[Toolset::TODO, Toolset::CLARIFY], None, dir.path());
    let ToolPreparation::Blocked(reordered) =
        tools.prepare(&call("a", "list_todo", json!({}))).unwrap()
    else {
        panic!("unknown tool must block");
    };
    assert!(
        reordered.contains("Did you mean `todo_list`?"),
        "{reordered}"
    );
    assert!(reordered.contains("Available tools:"), "{reordered}");

    let ToolPreparation::Blocked(typo) = tools.prepare(&call("b", "todo_lsit", json!({}))).unwrap()
    else {
        panic!("unknown tool must block");
    };
    assert!(typo.contains("Did you mean `todo_list`?"), "{typo}");

    // A registered tool this session withholds gets no suggestion.
    let ToolPreparation::Blocked(withheld) = tools
        .prepare(&call("c", "read_file", json!({"path": "x"})))
        .unwrap()
    else {
        panic!("withheld tool must block");
    };
    assert!(
        withheld.contains("does not exist in this session"),
        "{withheld}"
    );
    assert!(!withheld.contains("Did you mean"), "{withheld}");

    // Blank name is terse and does not dump the catalog.
    let ToolPreparation::Blocked(blank) = tools.prepare(&call("d", "", json!({}))).unwrap() else {
        panic!("blank name must block");
    };
    assert!(blank.contains("tool name was empty"), "{blank}");
    assert!(!blank.contains("Available tools"), "{blank}");

    // Direct helper: tied closest names yield no suggestion.
    let valid = vec!["alpha".to_owned(), "abcd".to_owned(), "abce".to_owned()];
    let registered = valid.clone();
    assert_eq!(suggest_tool_name("abcf", &valid, &registered), None);
    assert_eq!(
        suggest_tool_name("alhpa", &valid, &registered),
        Some("alpha".to_owned())
    );
    let error = invalid_tool_name_error("alhpa", &valid, &registered);
    assert!(error.contains("Did you mean `alpha`?"));
}
