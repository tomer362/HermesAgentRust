use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc;

use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str], extra_env: &[(&str, String)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(profile.join("plugins/demo")).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\nmcp_servers:\n  ghp:\n    command: npx\n    args:\n      - '-y'\n      - '@scope/tool@1.2.3'\n  unpinned:\n    command: npx\n    args:\n      - tool\n",
    )
    .unwrap();
    std::fs::write(
        profile.join("plugins/demo/requirements.txt"),
        "requests==2.25.0\nflask>=2.0\n",
    )
    .unwrap();
}

fn loopback_osv() -> (String, String) {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            sender.send(base.clone()).unwrap();
            let app = axum::Router::new()
                .route(
                    "/v1/querybatch",
                    axum::routing::post(|request: axum::extract::Request| async move {
                        let body = axum::body::to_bytes(request.into_body(), usize::MAX)
                            .await
                            .unwrap();
                        let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let queries = payload["queries"].as_array().cloned().unwrap_or_default();
                        let results: Vec<serde_json::Value> = queries
                            .iter()
                            .map(|query| {
                                let name = query["package"]["name"].as_str().unwrap_or_default();
                                if name == "requests" {
                                    serde_json::json!({"vulns": [{"id": "OSV-2026-1"}]})
                                } else {
                                    serde_json::json!({})
                                }
                            })
                            .collect();
                        (
                            axum::http::StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            serde_json::json!({"results": results}).to_string(),
                        )
                    }),
                )
                .route(
                    "/v1/vulns/{id}",
                    axum::routing::get(
                        |axum::extract::Path(id): axum::extract::Path<String>| async move {
                            if id != "OSV-2026-1" {
                                return (
                                    axum::http::StatusCode::NOT_FOUND,
                                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                                    "{}".to_owned(),
                                );
                            }
                            let body = serde_json::json!({
                            "id": "OSV-2026-1",
                            "summary": "Request smuggling in old requests",
                            "database_specific": {"severity": "HIGH"},
                            "affected": [{
                                "ranges": [{"events": [{"introduced": "0"}, {"fixed": "2.31.0"}]}]
                            }]
                        })
                        .to_string();
                            (
                                axum::http::StatusCode::OK,
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                body,
                            )
                        },
                    ),
                );
            axum::serve(listener, app).await.unwrap();
        });
    });
    let base = receiver.recv().unwrap();
    (
        format!("{base}/v1/querybatch"),
        format!("{base}/v1/vulns/{{vid}}"),
    )
}

#[test]
fn audit_reports_pinned_plugin_and_mcp_findings_with_injectable_osv() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    let (batch, vuln) = loopback_osv();
    let env = [
        ("HERMES_OSV_BATCH_URL", batch.clone()),
        ("HERMES_OSV_VULN_URL", vuln.clone()),
    ];

    let json = cli(
        &state,
        &["security", "audit", "--json", "--fail-on", "high"],
        &env,
    );
    assert_eq!(json.status.code(), Some(1), "{}", stderr(&json));
    let payload: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(payload["total_components_scanned"], 2);
    assert_eq!(payload["finding_count"], 1);
    assert_eq!(payload["findings"][0]["package"], "requests");
    assert_eq!(payload["findings"][0]["version"], "2.25.0");
    assert_eq!(payload["findings"][0]["source"], "plugin:demo");
    assert_eq!(payload["findings"][0]["vuln_id"], "OSV-2026-1");
    assert_eq!(payload["findings"][0]["severity"], "HIGH");
    assert_eq!(
        payload["findings"][0]["fixed_versions"],
        serde_json::json!(["2.31.0"])
    );

    // Higher threshold passes.
    let critical = cli(
        &state,
        &["security", "audit", "--fail-on", "critical"],
        &env,
    );
    assert!(critical.status.success(), "{}", stderr(&critical));
    let text = stdout(&critical);
    assert!(
        text.contains("Found 1 known vulnerability finding(s) across 2 component(s):"),
        "{text}"
    );
    assert!(text.contains("[plugin:demo]"), "{text}");
    assert!(
        text.contains("HIGH      requests==2.25.0  OSV-2026-1"),
        "{text}"
    );
    assert!(text.contains("fixed in: 2.31.0"), "{text}");

    // Skipping plugins leaves only the pinned MCP server, which has no findings.
    let mcp_only = cli(
        &state,
        &["security", "audit", "--skip-plugins", "--json"],
        &env,
    );
    assert!(mcp_only.status.success(), "{}", stderr(&mcp_only));
    let payload: serde_json::Value = serde_json::from_str(stdout(&mcp_only).trim()).unwrap();
    assert_eq!(payload["total_components_scanned"], 1);
    assert_eq!(payload["finding_count"], 0);

    let bare = cli(&state, &["security"], &env);
    assert!(bare.status.success(), "{}", stderr(&bare));
    assert!(
        stdout(&bare).contains("Found 1 known vulnerability finding(s)"),
        "{}",
        stdout(&bare)
    );

    let none = cli(
        &state,
        &["security", "audit", "--skip-plugins", "--skip-mcp"],
        &env,
    );
    assert!(none.status.success(), "{}", stderr(&none));
    assert!(
        stdout(&none).contains("No components discovered"),
        "{}",
        stdout(&none)
    );
}

#[test]
fn audit_reports_network_failure_as_exit_two() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state);
    // Port 1 refuses connections deterministically.
    let env = [
        (
            "HERMES_OSV_BATCH_URL",
            "http://127.0.0.1:1/v1/querybatch".to_owned(),
        ),
        (
            "HERMES_OSV_VULN_URL",
            "http://127.0.0.1:1/v1/vulns/{vid}".to_owned(),
        ),
    ];
    let failed = cli(&state, &["security", "audit", "--json"], &env);
    assert_eq!(failed.status.code(), Some(2));
    assert!(
        stderr(&failed).contains("audit failed"),
        "{}",
        stderr(&failed)
    );
}

#[test]
fn security_audit_surfaces_startup_posture_warnings_in_json_and_text() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "platforms:\n  api_server:\n    enabled: true\n    extra:\n      host: 0.0.0.0\n",
    )
    .unwrap();
    let env = [("API_SERVER_KEY", String::new())];
    let json = cli(
        &state,
        &[
            "security",
            "audit",
            "--json",
            "--skip-plugins",
            "--skip-mcp",
        ],
        &env,
    );
    assert!(json.status.success(), "{}", stderr(&json));
    let payload: serde_json::Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(payload["total_components_scanned"], 0);
    assert_eq!(payload["finding_count"], 0);
    let warnings = payload["posture_warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("NO API_SERVER_KEY"))),
        "{payload}"
    );
    let human = cli(
        &state,
        &["security", "audit", "--skip-plugins", "--skip-mcp"],
        &env,
    );
    assert!(human.status.success(), "{}", stderr(&human));
    let text = stdout(&human);
    assert!(text.contains("No components discovered"), "{text}");
    assert!(text.contains("Security posture warnings:"), "{text}");
    assert!(text.contains("NO API_SERVER_KEY"), "{text}");
}
