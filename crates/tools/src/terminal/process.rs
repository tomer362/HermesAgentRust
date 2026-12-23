//! The `process_manage` tool of upstream `tools/process_manage_tool.py`.

use serde_json::{Value, json};

use super::background::Registry;

pub const TOOL: &str = "process_manage";

const DESCRIPTION: &str = "Poll, wait on, send input to, or kill terminal(background=true) processes. Completed results remain retrievable by session_id when resuming their owning conversation (up to 7 days, newest 64 results per profile; rolling output tail). poll: status + new output. log: full output, paged. wait: block until exit or timeout (partial output on timeout). write vs submit: submit appends Enter — use it to answer prompts; write sends raw bytes, no newline. close: EOF stdin. resize: set a PTY's rows/cols. kill: terminate. handoff (subagents only): transfer a running process you started to your parent agent, which then receives its completion; `data` = one sentence on its purpose. Subagent-owned processes are otherwise killed when the subagent finishes and their notifications never reach the parent.";

/// The model-facing definition, exactly upstream's `PROCESS_SCHEMA`.
pub fn definition() -> Value {
    json!({
        "name": TOOL,
        "description": DESCRIPTION,
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "poll", "log", "wait", "kill", "write", "submit", "close", "resize", "handoff"]
                },
                "session_id": {
                    "type": "string",
                    "description": "From terminal background output; any unique prefix works ('4dae' for proc_4dae56ca81f6). Required except for 'list'."
                },
                "data": {
                    "type": "string",
                    "description": "Stdin text for write/submit; purpose sentence for handoff."
                },
                "timeout": {
                    "type": "integer",
                    "description": "Max seconds for 'wait'.",
                    "minimum": 1
                },
                "offset": {
                    "type": "integer",
                    "description": "Log line offset (default: last 200)."
                },
                "acknowledge": {
                    "type": "boolean",
                    "description": "'poll' on an exited process: you handled its result, so skip its notify_on_complete turn."
                },
                "limit": {
                    "type": "integer",
                    "description": "Max log lines.",
                    "minimum": 1
                },
                "rows": {
                    "type": "integer",
                    "description": "PTY rows for resize.",
                    "minimum": 1,
                    "maximum": 1000
                },
                "cols": {
                    "type": "integer",
                    "description": "PTY columns for resize.",
                    "minimum": 1,
                    "maximum": 2000
                }
            },
            "required": ["action"]
        }
    })
}

fn tool_error(message: &str) -> String {
    json!({"error": message}).to_string()
}

/// Python `str()` of a JSON scalar, as upstream coerces `session_id`.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

fn integer(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|float| float as i64))
}

pub async fn invoke(registry: &Registry, arguments: &Value) -> String {
    let args = arguments.as_object().cloned().unwrap_or_default();
    let action = args.get("action").map(text).unwrap_or_default();
    let session_id = args
        .get("session_id")
        .filter(|value| !value.is_null())
        .map(text)
        .unwrap_or_default();
    if action == "list" {
        return registry.list().to_string();
    }
    if action == "handoff" {
        if session_id.is_empty() {
            return tool_error("session_id is required for handoff");
        }
        return json!({"error": "handoff is only available to a running subagent with a live parent; you are not one."}).to_string();
    }
    let known = [
        "poll", "log", "wait", "kill", "write", "submit", "close", "resize",
    ];
    if known.contains(&action.as_str()) {
        if session_id.is_empty() {
            return tool_error(&format!("session_id is required for {action}"));
        }
        let result = match action.as_str() {
            "poll" => registry.poll_acknowledge(
                &session_id,
                args.get("acknowledge")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            "log" => {
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 200,
                    other => integer(other).unwrap_or(200),
                };
                registry.read_log(&session_id, integer(args.get("offset")), limit)
            }
            "wait" => {
                registry
                    .wait(&session_id, integer(args.get("timeout")))
                    .await
            }
            "kill" => registry.kill(&session_id).await,
            "write" => {
                let data = args.get("data").map(text).unwrap_or_default();
                registry.write_stdin(&session_id, &data)
            }
            "submit" => {
                let data = args.get("data").map(text).unwrap_or_default();
                registry.submit_stdin(&session_id, &data)
            }
            "close" => registry.close_stdin(&session_id),
            "resize" => match (integer(args.get("rows")), integer(args.get("cols"))) {
                (Some(rows), Some(cols)) if rows > 0 && cols > 0 => registry.resize(
                    &session_id,
                    u16::try_from(rows.clamp(1, 1000)).unwrap_or(1000),
                    u16::try_from(cols.clamp(1, 2000)).unwrap_or(2000),
                ),
                _ => json!({
                    "status": "error",
                    "error": "resize requires positive integer rows and cols",
                }),
            },
            _ => registry.write_stdin(&session_id, ""),
        };
        return result.to_string();
    }
    tool_error(&format!(
        "Unknown process action: {action}. Use: list, poll, log, wait, kill, write, submit, close, resize, handoff"
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use hermes_exec::{ExecBackend, LocalBackend};
    use serde_json::json;

    use super::*;

    async fn call(registry: &Registry, arguments: Value) -> Value {
        serde_json::from_str(&invoke(registry, &arguments).await).unwrap()
    }

    #[tokio::test]
    async fn process_manage_routes_write_submit_close_and_resize() {
        let registry = Registry::default();
        let backend: Arc<dyn ExecBackend> = Arc::new(LocalBackend);
        let process = registry
            .spawn_with_pty(&backend, "cat", &std::env::temp_dir(), true)
            .unwrap();
        let id = process.id();

        let resized = call(
            &registry,
            json!({"action": "resize", "session_id": id, "rows": 40, "cols": 100}),
        )
        .await;
        assert_eq!(resized["status"], "ok", "{resized}");
        assert_eq!(resized["rows"], 40);
        assert_eq!(resized["cols"], 100);

        let written = call(
            &registry,
            json!({"action": "write", "session_id": id, "data": "ping"}),
        )
        .await;
        assert_eq!(written["status"], "ok", "{written}");
        assert_eq!(written["bytes_written"], 4);

        let submitted = call(
            &registry,
            json!({"action": "submit", "session_id": id, "data": "pong"}),
        )
        .await;
        assert_eq!(submitted["status"], "ok", "{submitted}");
        assert_eq!(submitted["bytes_written"], 5);

        for _ in 0..100 {
            let poll = call(&registry, json!({"action": "poll", "session_id": id})).await;
            if poll["output_preview"]
                .as_str()
                .is_some_and(|text| text.contains("pong"))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let closed = call(&registry, json!({"action": "close", "session_id": id})).await;
        assert_eq!(closed["status"], "ok", "{closed}");
        assert_eq!(closed["message"], "EOF sent");

        let missing = call(&registry, json!({"action": "resize", "session_id": id})).await;
        assert_eq!(missing["status"], "error");
        assert_eq!(
            missing["error"],
            "resize requires positive integer rows and cols"
        );
        for _ in 0..100 {
            if registry.poll(id)["status"] == "exited" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(registry.poll(id)["status"], "exited");
        assert_eq!(registry.kill(id).await["status"], "already_exited");
    }
}
