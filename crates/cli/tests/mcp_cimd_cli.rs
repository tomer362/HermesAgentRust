#![forbid(unsafe_code)]

//! CLI `hermes mcp cimd` show/publish paths: profile saved-document generation, config-sourced
//! client metadata URL, explicit `--client-id`/`--output` publishing and checkout default loading.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use hermes_tools::mcp::{CimdDocument, profile_cimd_path};
use serde_json::Value;
use tempfile::TempDir;

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn seed(state: &Path, config: &str) -> PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn cimd_command_publishes_profile_and_checkout_documents() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let custom_url = "https://mcp.example.test/oauth/client-metadata.json";
    let profile = seed(
        &state,
        &format!(
            "model:\n  default: safe-model\nmcp_servers:\n  hosted:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n    oauth:\n      client_metadata_url: {custom_url}\n"
        ),
    );

    // Default report before publish: built-in document, nothing saved.
    let initial = cli(&state, &["mcp", "cimd", "--json"]);
    assert!(initial.status.success(), "{}", stderr(&initial));
    let report: Value = serde_json::from_str(&stdout(&initial)).unwrap();
    assert_eq!(report["source"], "default");
    assert_eq!(report["saved"], false);
    assert_eq!(report["published"], false);
    assert_eq!(
        report["document"]["client_id"],
        hermes_tools::mcp::CIMD_CLIENT_METADATA_URL
    );
    assert!(!profile_cimd_path(&profile).exists());

    // Publish picks the profile's configured oauth.client_metadata_url.
    let published = cli(&state, &["mcp", "cimd", "--publish", "--json"]);
    assert!(published.status.success(), "{}", stderr(&published));
    let report: Value = serde_json::from_str(&stdout(&published)).unwrap();
    assert_eq!(report["source"], "config");
    assert_eq!(report["published"], true);
    assert_eq!(report["saved"], true);
    assert_eq!(report["document"]["client_id"], custom_url);
    assert_eq!(report["document"]["application_type"], "native");
    assert_eq!(
        report["document"]["redirect_uris"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
    let saved_path = profile_cimd_path(&profile);
    assert_eq!(
        std::fs::canonicalize(report["location"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&saved_path).unwrap()
    );
    let saved = CimdDocument::from_json(&report["document"]).unwrap();
    let on_disk = CimdDocument::from_json(
        &serde_json::from_slice(&std::fs::read(&saved_path).unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(saved, on_disk);

    // Subsequent display reports the saved document as the effective hosted one.
    let displayed = cli(&state, &["mcp", "cimd", "--json"]);
    assert!(displayed.status.success(), "{}", stderr(&displayed));
    let report: Value = serde_json::from_str(&stdout(&displayed)).unwrap();
    assert_eq!(report["source"], "saved");
    assert_eq!(report["saved"], true);
    assert_eq!(report["document"], serde_json::to_value(&saved).unwrap());
    let human = cli(&state, &["mcp", "cimd"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(stdout(&human).contains("Client ID:"), "{}", stdout(&human));
    assert!(
        stdout(&human).contains("Saved document:"),
        "{}",
        stdout(&human)
    );

    // Explicit client id + output path writes a custom file and leaves the profile untouched.
    let output_path = temporary.path().join("hosted/client-metadata.json");
    let explicit = cli(
        &state,
        &[
            "mcp",
            "cimd",
            "--publish",
            "--client-id",
            "https://selfhosted.example.test/oauth/client-metadata.json",
            "--output",
            output_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(explicit.status.success(), "{}", stderr(&explicit));
    let report: Value = serde_json::from_str(&stdout(&explicit)).unwrap();
    assert_eq!(report["source"], "client_id");
    assert_eq!(report["published"], true);
    assert_eq!(
        report["document"]["client_id"],
        "https://selfhosted.example.test/oauth/client-metadata.json"
    );
    assert_eq!(
        std::fs::canonicalize(report["location"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&output_path).unwrap()
    );
    assert!(output_path.is_file());
    assert_eq!(
        CimdDocument::from_json(
            &serde_json::from_slice(&std::fs::read(&output_path).unwrap()).unwrap()
        )
        .unwrap()
        .client_id,
        "https://selfhosted.example.test/oauth/client-metadata.json"
    );
    assert_eq!(
        CimdDocument::from_json(
            &serde_json::from_slice(&std::fs::read(&saved_path).unwrap()).unwrap()
        )
        .unwrap(),
        saved
    );

    // Checkout static document is loaded when `--checkout` is supplied and can be published.
    let checkout = temporary.path().join("checkout");
    let checkout_doc_path = checkout.join("website/static/oauth/client-metadata.json");
    std::fs::create_dir_all(checkout_doc_path.parent().unwrap()).unwrap();
    let checkout_doc = CimdDocument::for_client_id(
        "https://checkout.example.test/oauth/client-metadata.json",
        &hermes_tools::mcp::CIMD_REDIRECT_HOSTS,
        &hermes_tools::mcp::CIMD_PORTS,
    )
    .unwrap();
    std::fs::write(
        &checkout_doc_path,
        serde_json::to_vec_pretty(&checkout_doc.to_json()).unwrap(),
    )
    .unwrap();
    let from_checkout = cli(
        &state,
        &[
            "mcp",
            "cimd",
            "--checkout",
            checkout.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(from_checkout.status.success(), "{}", stderr(&from_checkout));
    let report: Value = serde_json::from_str(&stdout(&from_checkout)).unwrap();
    assert_eq!(report["source"], "checkout");
    assert_eq!(report["document"]["client_id"], checkout_doc.client_id);
    let publish_checkout = cli(
        &state,
        &[
            "mcp",
            "cimd",
            "--checkout",
            checkout.to_str().unwrap(),
            "--publish",
            "--json",
        ],
    );
    assert!(
        publish_checkout.status.success(),
        "{}",
        stderr(&publish_checkout)
    );
    let report: Value = serde_json::from_str(&stdout(&publish_checkout)).unwrap();
    assert_eq!(report["published"], true);
    assert_eq!(report["document"]["client_id"], checkout_doc.client_id);
    assert_eq!(
        CimdDocument::from_json(
            &serde_json::from_slice(&std::fs::read(&saved_path).unwrap()).unwrap()
        )
        .unwrap()
        .client_id,
        checkout_doc.client_id
    );

    // Invalid URLs fail before writing anything.
    let invalid = cli(
        &state,
        &[
            "mcp",
            "cimd",
            "--publish",
            "--client-id",
            "http://bad.test/doc.json",
        ],
    );
    assert!(!invalid.status.success());
    assert!(
        stderr(&invalid).contains("invalid CIMD document")
            || stdout(&invalid).contains("invalid CIMD document"),
        "{} {}",
        stdout(&invalid),
        stderr(&invalid)
    );
}
