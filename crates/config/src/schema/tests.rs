use super::{Config, KEYS, Value};
use crate::approval::{ApprovalMode, ApprovalPolicy};
use crate::memory::MemoryConfig;
use crate::model::ModelConfig;

#[test]
fn defaults_match_upstream_default_config() {
    let config = Config::default();
    assert_eq!(config._config_version, 56);
    assert_eq!(config.agent.api_max_retries, 3);
    assert_eq!(config.agent.max_turns, None);
    assert_eq!(config.agent.gateway_timeout, 1800);
    assert_eq!(config.compression.threshold, 0.5);
    assert_eq!(config.compression.protect_last_n, 20);
    assert_eq!(config.compression.protect_first_n, 3);
    assert!(config.compression.enabled);
    assert_eq!(config.approvals.mode, "smart");
    assert_eq!(config.approvals.timeout, 300);
    assert_eq!(config.approvals.cron_mode, "deny");
    assert_eq!(config.terminal.backend, "local");
    assert_eq!(config.terminal.timeout, 180);
    assert_eq!(config.display.skin, "default");
    assert_eq!(config.streaming.cursor, " \u{2589}");
    assert_eq!(config.tool_loop_guardrails.warn_after.exact_failure, 2);
    assert_eq!(
        config
            .tool_loop_guardrails
            .hard_stop_after
            .same_tool_failure,
        8
    );
    assert!(config.cron.catch_up_missed);
    assert_eq!(config.memory.memory_char_limit, 2200);
    assert_eq!(config.toolsets, vec!["hermes-cli".to_owned()]);
    assert_eq!(config.model.default, "");
    assert!(config.group_sessions_per_user);
    assert_eq!(config.container_memory, 5120);
}

#[test]
fn empty_and_non_mapping_documents_give_defaults() {
    assert_eq!(Config::parse("").unwrap(), Config::default());
    assert_eq!(Config::parse("{}").unwrap(), Config::default());
    assert_eq!(Config::parse("- a\n- b\n").unwrap(), Config::default());
    assert!(Config::parse("a: [unclosed").is_err());
}

#[test]
fn config_yaml_overrides_defaults_and_keeps_sibling_defaults() {
    let config = Config::parse(
        "compression:\n  threshold: 0.8\nterminal:\n  timeout: 30\n  cwd: /work\ntoolsets: [web, file]\n",
    )
    .unwrap();
    assert_eq!(config.compression.threshold, 0.8);
    assert_eq!(config.compression.protect_last_n, 20);
    assert_eq!(config.terminal.timeout, 30);
    assert_eq!(config.terminal.cwd, "/work");
    assert_eq!(config.terminal.backend, "local");
    assert_eq!(config.toolsets, ["web", "file"]);
    // An integer is accepted where a float is expected, as in Python.
    assert_eq!(
        Config::parse("compression: {threshold: 1}")
            .unwrap()
            .compression
            .threshold,
        1.0
    );
}

#[test]
fn unknown_keys_null_sections_and_wrong_types_fall_back_to_defaults() {
    let config = Config::parse(
        "future_key: 1\nagent:\n  brand_new: x\n  api_max_retries: many\nterminal:\ncompression: nope\n",
    )
    .unwrap();
    assert_eq!(config, Config::default());
}

#[test]
fn env_references_expand_from_the_supplied_environment_only() {
    let env = |name: &str| match name {
        "SKIN" => Some("mono".to_owned()),
        "DIR" => Some("/srv".to_owned()),
        _ => None,
    };
    let config = Config::parse_with_env(
        "display:\n  skin: ${SKIN}\nterminal:\n  cwd: '${env:DIR}/x'\n  home_mode: ${MISSING}\n  temp_dir: '${bitwarden:KEY}'\n",
        &env,
    )
    .unwrap();
    assert_eq!(config.display.skin, "mono");
    assert_eq!(config.terminal.cwd, "/srv/x");
    assert_eq!(config.terminal.home_mode, "${MISSING}");
    assert_eq!(config.terminal.temp_dir, "${bitwarden:KEY}");
    // Without an environment the references stay verbatim.
    let bare = Config::parse("display: {skin: '${SKIN}'}").unwrap();
    assert_eq!(bare.display.skin, "${SKIN}");
}

#[test]
fn legacy_root_max_turns_moves_under_agent_unless_agent_sets_it() {
    assert_eq!(
        Config::parse("max_turns: 40").unwrap().agent.max_turns,
        Some(40)
    );
    assert_eq!(
        Config::parse("max_turns: 40\nagent: {max_turns: 7}")
            .unwrap()
            .agent
            .max_turns,
        Some(7)
    );
    assert_eq!(Config::parse("agent:\n").unwrap().agent.max_turns, None);
}

#[test]
fn model_may_be_a_bare_string_or_a_mapping() {
    let bare = Config::parse("model: anthropic/claude-sonnet-4\n").unwrap();
    assert_eq!(bare.model.default, "anthropic/claude-sonnet-4");
    let mapping = Config::parse(
        "model:\n  default: m\n  provider: p\n  context_length: 1000\n  max_tokens: 50\n  persist_switch_by_default: true\n",
    )
    .unwrap();
    assert_eq!(mapping.model.default, "m");
    assert_eq!(mapping.model.provider, "p");
    assert_eq!(mapping.model.context_length, Some(1000));
    assert_eq!(mapping.model.max_tokens, Some(50));
    assert!(mapping.model.persist_switch_by_default);
}

#[test]
fn free_form_maps_and_lists_are_kept_as_raw_values() {
    let config = Config::parse(
        "platform_toolsets:\n  cli: [todo]\nmcp_servers:\n  a: {command: x}\nagent:\n  reasoning_overrides: {m: high}\n",
    )
    .unwrap();
    assert_eq!(
        config.platform_toolsets.get("cli"),
        Some(&Value::Seq(vec![Value::Str("todo".to_owned())]))
    );
    assert_eq!(
        config.mcp_servers.get("a").and_then(|a| a.get("command")),
        Some(&Value::Str("x".to_owned()))
    );
    assert_eq!(
        config.agent.reasoning_overrides.get("m"),
        Some(&Value::Str("high".to_owned()))
    );
}

#[test]
fn per_feature_parsers_agree_with_the_schema_on_defaults() {
    let config = Config::default();
    let memory = MemoryConfig::default();
    assert_eq!(memory.memory_enabled, config.memory.memory_enabled);
    assert_eq!(
        memory.user_profile_enabled,
        config.memory.user_profile_enabled
    );
    assert_eq!(memory.write_approval, config.memory.write_approval);
    assert_eq!(
        memory.memory_char_limit as i64,
        config.memory.memory_char_limit
    );
    assert_eq!(memory.user_char_limit as i64, config.memory.user_char_limit);

    let approval = ApprovalPolicy::parse("").unwrap();
    assert_eq!(approval.timeout as i64, config.approvals.timeout);
    assert_eq!(approval.mode, ApprovalMode::Smart);
    assert_eq!(config.approvals.mode, "smart");

    let model = ModelConfig::parse("").unwrap();
    assert!(
        model
            .compression
            .enabled
            .is_none_or(|on| on == config.compression.enabled)
    );
    assert_eq!(
        model.cron_catch_up_missed.unwrap_or(true),
        config.cron.catch_up_missed
    );
}

#[test]
fn per_feature_parsers_agree_with_the_schema_on_explicit_values() {
    let document = "memory:\n  memory_char_limit: 100\n  user_char_limit: 7\napprovals:\n  timeout: 12\ncompression:\n  threshold: 0.7\n  protect_last_n: 5\nmodel:\n  default: m\n  provider: p\n  context_length: 9000\ncron:\n  catch_up_missed: false\n";
    let config = Config::parse(document).unwrap();
    let memory = MemoryConfig::parse(document).unwrap();
    assert_eq!(
        memory.memory_char_limit as i64,
        config.memory.memory_char_limit
    );
    assert_eq!(memory.user_char_limit as i64, config.memory.user_char_limit);
    assert_eq!(
        ApprovalPolicy::parse(document).unwrap().timeout as i64,
        config.approvals.timeout
    );
    let model = ModelConfig::parse(document).unwrap();
    assert_eq!(model.model.as_deref(), Some(config.model.default.as_str()));
    assert_eq!(
        model.provider.as_deref(),
        Some(config.model.provider.as_str())
    );
    assert_eq!(
        model.context_length,
        config.model.context_length.map(|n| n as u64)
    );
    assert_eq!(
        model.cron_catch_up_missed,
        Some(config.cron.catch_up_missed)
    );
    assert_eq!(
        model.compression.protect_last_n,
        Some(config.compression.protect_last_n as usize)
    );
}

#[test]
fn schema_models_native_provider_and_auxiliary_route_keys() {
    for key in [
        "model.region",
        "model.deployment",
        "model.api_version",
        "model.auth_mode",
        "model.credentials",
        "model.profile",
        "model.key_env",
        "model.project_id",
        "model.entra_scope",
        "auxiliary.compression.region",
        "auxiliary.compression.deployment",
        "auxiliary.compression.api_version",
        "auxiliary.compression.auth_mode",
        "auxiliary.compression.credentials",
        "auxiliary.compression.profile",
        "auxiliary.compression.project_id",
        "auxiliary.compression.entra_scope",
    ] {
        assert!(KEYS.contains(&key), "schema KEYS missing {key}");
    }
    let config = Config::parse(
        "model:\n  provider: bedrock\n  region: eu-west-1\n  entra:\n    scope: https://custom.example/.default\nauxiliary:\n  compression:\n    provider: bedrock\n    region: ap-southeast-2\n",
    )
    .unwrap();
    assert_eq!(config.model.region.as_deref(), Some("eu-west-1"));
    assert_eq!(
        config.auxiliary.compression.region.as_deref(),
        Some("ap-southeast-2")
    );
}

#[test]
fn schema_covers_every_modelled_config_key_row() {
    // Rows in the inventory that are prose fragments of the example file, not keys.
    const NOT_KEYS: &[&str] = &["agent.interrupt", "agent.compression", "unchanged"];
    let tsv = include_str!("../../../../PORT_SPEC/inventory/config_keys.tsv");
    let mut missing = Vec::new();
    for row in tsv.lines().skip(1) {
        let id = row.split('\t').next().unwrap();
        let key = id.strip_prefix("config:").unwrap();
        if NOT_KEYS.contains(&key) {
            continue;
        }
        // A key is covered by its own leaf, by leaves below it (a section), or by a
        // free-form map leaf above it (e.g. `platform_toolsets.cli`).
        let covered = KEYS.iter().any(|known| {
            *known == key
                || known.starts_with(&format!("{key}."))
                || key.starts_with(&format!("{known}."))
        });
        if !covered {
            missing.push(key.to_owned());
        }
    }
    assert!(
        missing.is_empty(),
        "keys missing from the schema: {missing:?}"
    );
}
