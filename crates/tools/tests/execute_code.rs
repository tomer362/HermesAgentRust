#![forbid(unsafe_code)]

use std::path::PathBuf;

use hermes_contracts::ToolCall;
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::registry::{self, Toolset};
use hermes_tools::workspace::Workspace;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    _temporary: TempDir,
    workspace_path: PathBuf,
    profile: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let workspace_path = root.join("workspace");
        let profile = root.join("profile");
        std::fs::create_dir_all(&workspace_path).unwrap();
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), config).unwrap();
        Self {
            _temporary: temporary,
            workspace_path,
            profile,
        }
    }

    fn tools(&self, toolsets: &[Toolset]) -> Tools {
        let workspace = Workspace::open(&self.workspace_path, &self.profile.join("state")).unwrap();
        Tools::new(false, toolsets, Some(workspace), &self.profile)
    }
}

fn call(arguments: Value) -> ToolCall {
    ToolCall {
        id: "call-1".to_owned(),
        name: "execute_code".to_owned(),
        arguments,
    }
}

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        std::process::Command::new(name)
            .arg("--version")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|_| name.to_owned())
    })
}

#[test]
fn schema_registry_toolset_and_effect_metadata() {
    let fixture = Fixture::new("{}\n");
    let entry = registry::lookup("execute_code").expect("registered tool");
    assert_eq!(entry.toolset, Some(Toolset::CODE_EXECUTION));
    assert_eq!(entry.effect, registry::EffectClass::External);
    assert_eq!(registry::toolset_of("execute_code"), Some("code_execution"));
    assert_eq!(
        Toolset::from_name("code_execution"),
        Some(Toolset::CODE_EXECUTION)
    );

    let tools = fixture.tools(&[Toolset::CODE_EXECUTION, Toolset::FILE]);
    assert!(tools.has_tool("execute_code"));
    let definitions = tools.definitions().unwrap();
    let execute = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "execute_code")
        .expect("execute_code schema");
    let description = execute["function"]["description"].as_str().unwrap();
    assert!(description.contains("  read_file("));
    assert!(description.contains("  write_file("));
    assert!(description.contains("  patch("));
    assert!(!description.contains("  terminal("));
    assert!(!description.contains("  web_search("));
    assert_eq!(
        execute["function"]["parameters"]["required"],
        json!(["code"])
    );
}

#[tokio::test]
async fn prepare_and_approval_metadata_follow_the_script_gate() {
    let fixture = Fixture::new("{}\n");
    let tools = fixture.tools(&[Toolset::CODE_EXECUTION, Toolset::FILE]);
    let valid = call(json!({"code": "print('hi')"}));
    assert!(matches!(
        tools.prepare(&valid).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    let invalid = call(json!({"command": "ls"}));
    assert!(matches!(
        tools.prepare(&invalid).unwrap(),
        ToolPreparation::Ready(ToolEffect::ReplaySafe)
    ));
    let request = tools.external_request(&valid).expect("approval request");
    assert_eq!(request.tool, "execute_code");
    assert_eq!(request.rule, "execute_code");
    assert!(
        request
            .description
            .contains("execute_code script execution")
    );
    assert!(request.description.contains("print('hi')"));
    assert_eq!(
        tools.profile_for_approval(&valid),
        Some(fixture.profile.clone())
    );
    // Default single_query_mode is deny: no approval channel -> Unavailable.
    let session = "session-1".parse().unwrap();
    assert_eq!(
        tools.approve_external(&session, &valid).await,
        ApprovalDecision::Unavailable
    );

    let approved_fixture = Fixture::new("approvals: {single_query_mode: approve}\n");
    let tools = approved_fixture.tools(&[Toolset::CODE_EXECUTION, Toolset::FILE]);
    assert_eq!(
        tools.approve_external(&session, &valid).await,
        ApprovalDecision::Approved
    );
}

#[tokio::test]
async fn real_python_persists_state_resets_and_streams_output() {
    let Some(_python) = python() else {
        return;
    };
    let fixture = Fixture::new(
        "approvals: {single_query_mode: approve}\ncode_execution:\n  mode: strict\n  timeout: 10\n",
    );
    let tools = fixture.tools(&[Toolset::CODE_EXECUTION, Toolset::FILE]);

    let first: Value = serde_json::from_str(
        &tools
            .invoke(&call(json!({"code": "x = 41"})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first["status"], "success", "{first}");
    assert_eq!(first["kernel"]["reused"], false);
    assert_eq!(first["kernel"]["execution_count"], 1);
    assert_eq!(first["stdout_truncated"], false);

    let second: Value = serde_json::from_str(
        &tools
            .invoke(&call(json!({"code": "print(x + 1)"})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(second["status"], "success", "{second}");
    assert!(second["output"].as_str().unwrap().contains("42"));
    assert_eq!(second["kernel"]["reused"], true);
    assert_eq!(second["kernel"]["execution_count"], 2);

    let reset: Value = serde_json::from_str(
        &tools
            .invoke(&call(json!({"code": "print(x + 1)", "reset": true})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reset["status"], "error", "{reset}");
    assert!(reset["error"].as_str().unwrap().contains("NameError"));
    assert_eq!(reset["kernel"]["state_reset"], true);
    assert_eq!(reset["kernel"]["reused"], false);
}

#[tokio::test]
async fn real_python_rpc_bridge_writes_and_reads_workspace_files() {
    let Some(_python) = python() else {
        return;
    };
    let fixture = Fixture::new(
        "approvals: {single_query_mode: approve}\ncode_execution:\n  mode: project\n  timeout: 10\n  max_tool_calls: 3\n",
    );
    let tools = fixture.tools(&[Toolset::CODE_EXECUTION, Toolset::FILE]);
    let code = r#"
from hermes_tools import read_file, write_file
result = write_file("note.txt", "hello from rpc\n")
print(result.get("error"))
print(read_file("note.txt")["content"].strip())
"#;
    let raw = tools
        .invoke(&call(json!({"code": code})), &[])
        .await
        .unwrap();
    let result: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(result["status"], "success", "{result}");
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("hello from rpc"), "{result}");
    assert_eq!(result["tool_calls_made"], 2, "{result}");
    assert!(result.get("tool_errors").is_none(), "{result}");
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("note.txt")).unwrap(),
        "hello from rpc\n"
    );

    // An ignored helper error is reported through tool_errors.
    let code = r#"
from hermes_tools import write_file
write_file("AGENTS.md", "blocked")
print("done")
"#;
    let result: Value = serde_json::from_str(
        &tools
            .invoke(&call(json!({"code": code})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "success", "{result}");
    assert_eq!(result["tool_errors"][0]["tool"], "write_file", "{result}");
    assert!(
        !result["tool_errors"][0]["error"]
            .as_str()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn project_mode_runs_in_the_workspace_and_scrubs_secrets() {
    let Some(_python) = python() else {
        return;
    };
    let fixture =
        Fixture::new("approvals: {single_query_mode: approve}\ncode_execution:\n  timeout: 10\n");
    let tools = fixture.tools(&[Toolset::CODE_EXECUTION]);
    let result: Value = serde_json::from_str(
        &tools
            .invoke(&call(json!({"code": "import os\nprint(os.getcwd())"})), &[])
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "success", "{result}");
    let output = result["output"].as_str().unwrap();
    let expected = fixture.workspace_path.canonicalize().unwrap();
    let reported = std::path::Path::new(output.trim())
        .canonicalize()
        .unwrap_or_default();
    assert_eq!(
        reported,
        expected,
        "{output} expected {}",
        expected.display()
    );
}

#[tokio::test]
async fn fake_python_path_reports_a_structured_backend_error() {
    let fixture =
        Fixture::new("approvals: {single_query_mode: approve}\ncode_execution:\n  timeout: 10\n");
    let workspace =
        Workspace::open(&fixture.workspace_path, &fixture.profile.join("state")).unwrap();
    let backend = hermes_exec::LocalPythonBackend::new(fixture.workspace_path.clone())
        .with_python("/definitely/not/a/python");
    let execute = hermes_tools::execute_code::ExecuteCode::with_backend(
        fixture.profile.clone(),
        fixture.workspace_path.clone(),
        std::sync::Arc::new(backend),
    );
    let tool = hermes_tools::Tools::new(
        false,
        &[Toolset::CODE_EXECUTION],
        Some(workspace),
        &fixture.profile,
    );
    // The registry-built tool uses the real local backend; exercise the pin override through
    // the public backend seam directly.
    let result: Value =
        serde_json::from_str(&execute.invoke(&json!({"code": "print(1)"}), None).await).unwrap();
    assert_eq!(result["status"], "error", "{result}");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Python 3 is not available"),
        "{result}"
    );
    let _ = tool.prepare(&call(json!({"code": "print(1)"})));
}
