use super::manifest::*;
use std::collections::BTreeSet;
use std::fs;

#[test]
fn discovery_matches_cli_layout_and_skips_root_categories() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("plugins/demo")).unwrap();
    fs::write(
        root.join("plugins/demo/plugin.yaml"),
        "name: demo-plugin\nversion: 1.2.0\ndescription: Demo\nprovides_tools: [demo_tool]\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/web/exa")).unwrap();
    fs::write(
        root.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/portable")).unwrap();
    fs::write(
        root.join("plugins/portable/plugin.json"),
        "{\"name\":\"portable-plugin\",\"version\":\"0.1\"}\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/memory")).unwrap();
    fs::write(
        root.join("plugins/memory/plugin.yaml"),
        "name: memory-plugin\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/empty")).unwrap();

    let (manifests, diagnostics) = discover_plugins(root);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let keys: Vec<&str> = manifests
        .iter()
        .map(|manifest| manifest.key.as_str())
        .collect();
    assert_eq!(keys, ["demo-plugin", "portable-plugin", "web/exa"]);
    assert_eq!(manifests[0].source, "user");
    assert_eq!(manifests[2].key, "web/exa");
    assert_eq!(manifests[2].dir, root.join("plugins/web/exa"));
    assert!(manifests[1].portable);
}

#[test]
fn selection_matches_identity_aliases_and_disabled_wins() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("plugins/web/exa")).unwrap();
    fs::write(
        root.join("plugins/web/exa/plugin.yaml"),
        "name: exa\nversion: 2.0.0\n",
    )
    .unwrap();
    let (manifests, _) = discover_plugins(root);
    let manifest = &manifests[0];
    let enabled = BTreeSet::from(["exa".to_owned()]);
    let disabled = BTreeSet::new();
    assert!(is_enabled(manifest, &enabled, &disabled));
    let disabled = BTreeSet::from(["web/exa".to_owned()]);
    assert!(!is_enabled(manifest, &enabled, &disabled));
    let (enabled, disabled) = enabled_selection(&serde_json::json!({
        "plugins": {"enabled": ["web/exa"], "disabled": []}
    }));
    assert!(is_enabled(manifest, &enabled, &disabled));
}

#[test]
fn load_order_honors_dependencies_and_cycles() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for (dir, name, dep) in [("a", "a", "b"), ("b", "b", ""), ("c", "c", "a")] {
        fs::create_dir_all(root.join("plugins").join(dir)).unwrap();
        let requires = if dep.is_empty() {
            String::new()
        } else {
            format!("requires_plugins:\n  - id: {dep}\n")
        };
        fs::write(
            root.join("plugins").join(dir).join("plugin.yaml"),
            format!("name: {name}\nversion: 1\n{requires}"),
        )
        .unwrap();
    }
    let (manifests, _) = discover_plugins(root);
    let (order, diagnostics) = load_order(&manifests);
    assert_eq!(order, ["b", "a", "c"]);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    fs::create_dir_all(root.join("plugins/d")).unwrap();
    fs::write(
        root.join("plugins/d/plugin.yaml"),
        "name: d\nversion: 1\nrequires_plugins:\n  - id: a\n",
    )
    .unwrap();
    fs::write(
        root.join("plugins/a/plugin.yaml"),
        "name: a\nversion: 1\nrequires_plugins:\n  - id: d\n",
    )
    .unwrap();
    let (manifests, _) = discover_plugins(root);
    let (order, diagnostics) = load_order(&manifests);
    assert_eq!(order, ["a", "b", "c", "d"]);
    assert!(diagnostics.iter().any(|message| message.contains("cycle")));
}

#[test]
fn validation_catches_manifest_contract_and_runtime_fields() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("plugin");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.yaml"),
        "name: sample\nversion: 1.0\ndescription: sample\nrequires_env: [lowercase]\ncapabilities: [unknown.cap]\nconfig_schema:\n  key: {type: wrong}\nmanifest_version: 3\npython_runtime: sidecar\n",
    )
    .unwrap();
    fs::write(dir.join("__init__.py"), "def register(ctx):\n    pass\n").unwrap();
    let report = validate_plugin_dir(&dir);
    assert!(!report.ok());
    let failed: Vec<&str> = report
        .checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| check.name.as_str())
        .collect();
    assert!(failed.contains(&"requires_env"), "{failed:?}");
    assert!(failed.contains(&"capabilities"), "{failed:?}");
    assert!(failed.contains(&"config schema"), "{failed:?}");
    assert!(failed.contains(&"python_runtime"), "{failed:?}");
    assert!(report.checks.iter().any(|c| c.name == "loadable" && c.ok));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("manifest_version"))
    );
}

#[test]
fn parse_manifest_scopes_declared_secret_env_and_tolerates_unknown_fields() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("p");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.yaml"),
        "name: p\nversion: 1\ntoken_env: EXTRA\nrequires_env:\n  - API_KEY\nconfig_schema:\n  secret:\n    type: secret\n    env: CUSTOM_TOKEN\n",
    )
    .unwrap();
    let manifest = parse_manifest(&dir, "user", "").unwrap();
    let envs = manifest.scoped_env_names();
    assert!(envs.contains("API_KEY"));
    assert!(envs.contains("CUSTOM_TOKEN"));
    let report = validate_plugin_dir(&dir);
    assert!(!report.ok(), "missing __init__.py fails loadable check");
}

#[test]
fn project_plugins_are_opt_in_and_override_user_plugins() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let project = temp.path().join("project-plugins");
    fs::create_dir_all(profile.join("plugins/demo")).unwrap();
    fs::write(
        profile.join("plugins/demo/plugin.yaml"),
        "name: demo-plugin\nversion: 1.0.0\n",
    )
    .unwrap();
    fs::create_dir_all(project.join("demo")).unwrap();
    fs::write(
        project.join("demo/plugin.yaml"),
        "name: demo-plugin\nversion: 2.0.0\n",
    )
    .unwrap();
    let (manifests, _) = discover_plugins_with_options(
        &profile,
        &PluginDiscoveryOptions {
            include_project: false,
            project_dir: None,
            entry_point_paths: Vec::new(),
        },
    );
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].source, "user");
    assert_eq!(manifests[0].version, "1.0.0");
    let (manifests, _) = discover_plugins_with_options(
        &profile,
        &PluginDiscoveryOptions {
            include_project: true,
            project_dir: Some(project),
            entry_point_paths: Vec::new(),
        },
    );
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].source, "project");
    assert_eq!(manifests[0].version, "2.0.0");
}

#[test]
fn entrypoint_discovery_reads_distribution_metadata_without_importing_code() {
    let temp = tempfile::tempdir().unwrap();
    let site = temp.path().join("site-packages");
    let dist = site.join("meta_plugin-1.2.3.dist-info");
    fs::create_dir_all(&dist).unwrap();
    fs::write(
        dist.join("METADATA"),
        "Metadata-Version: 2.1\nName: meta-plugin\nVersion: 1.2.3\nSummary: Metadata only\n\n",
    )
    .unwrap();
    fs::write(
        dist.join("entry_points.txt"),
        "[hermes_agent.plugins]\nmeta-plugin = meta_plugin:register\nbad name = x:y\n\n[hermes_agent.plugin_capabilities]\nmeta-plugin.tools.override = meta_plugin:register\nmeta-plugin.unknown.cap = meta_plugin:register\n",
    )
    .unwrap();
    let (manifests, diagnostics) = discover_entrypoint_manifests(&[site]);
    assert_eq!(manifests.len(), 1, "{diagnostics:?}");
    let manifest = &manifests[0];
    assert_eq!(manifest.key, "meta-plugin");
    assert_eq!(manifest.source, "entrypoint");
    assert_eq!(manifest.version, "1.2.3");
    assert_eq!(manifest.description, "Metadata only");
    assert_eq!(manifest.entrypoint.as_deref(), Some("meta_plugin:register"));
    assert_eq!(manifest.capabilities, vec!["tools.override".to_owned()]);
    assert!(
        diagnostics
            .iter()
            .any(|message| message.contains("invalid name")),
        "{diagnostics:?}"
    );
}
