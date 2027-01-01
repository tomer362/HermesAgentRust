//! GENERATED from upstream `DEFAULT_CONFIG` (hermes_cli/config_defaults.py) plus the
//! example-file-only keys; see `docs` in `schema.rs`. Do not edit by hand.

use crate::schema::{ModelSection, Value, section};

section! {
    FallbackConfig {
        min_switch_reset_seconds: i64 = 0,
    }
}

section! {
    DatabaseConfig {
        journal_mode: String = "wal".to_owned(),
        wal_autocheckpoint: Option<i64> = None,
        journal_size_limit: Option<i64> = None,
        synchronous: String = "FULL".to_owned(),
    }
}

section! {
    RuntimeConfig {
        nofile_soft_limit: i64 = 4096,
        malloc_arena_max: i64 = 4,
    }
}

section! {
    SessionConfig {
        terminal_continue: bool = true,
    }
}

section! {
    AttachmentsConfig {
        storage: String = "hermes-home".to_owned(),
    }
}

section! {
    AgentAgentCacheConfig {
        max_size: i64 = 128,
        idle_ttl_secs: i64 = 3600,
        memory_high_mb: String = "auto".to_owned(),
        max_evictions_per_pass: i64 = 16,
        protect_recent: i64 = 8,
    }
}

section! {
    AgentEmptyResponseGuardConfig {
        enabled: bool = true,
        cost_threshold_usd: f64 = 0.25,
    }
}

section! {
    AgentTurnLivenessConfig {
        timeout_s: f64 = 600.0,
        poll_s: f64 = 15.0,
    }
}

section! {
    AgentConfig {
        max_turns: Option<i64> = None,
        budget_warning_ratio: Option<f64> = None,
        run_budget_seconds: Option<i64> = None,
        gateway_timeout: i64 = 1800,
        gateway_turn_lease_timeout: i64 = 5,
        agent_cache: AgentAgentCacheConfig = AgentAgentCacheConfig::default(),
        restart_drain_timeout: i64 = 0,
        cron_drain_timeout: i64 = 30,
        restart_after_turn_timeout: i64 = 1800,
        build_wait_timeout: i64 = 600,
        api_max_retries: i64 = 3,
        codex_request_compression: bool = true,
        auto_recovery_cycles: i64 = 5,
        stream_drain_timeout: f64 = 2.0,
        empty_response_guard: AgentEmptyResponseGuardConfig = AgentEmptyResponseGuardConfig::default(),
        service_tier: String = "".to_owned(),
        fast_auto_seconds: i64 = 60,
        text_verbosity: String = "".to_owned(),
        daybreak: bool = false,
        tool_use_enforcement: String = "auto".to_owned(),
        execution_guidance: String = "auto".to_owned(),
        intent_ack_continuation: String = "auto".to_owned(),
        stall_guards: bool = true,
        task_completion_guidance: bool = true,
        parallel_tool_call_guidance: bool = true,
        environment_probe: bool = true,
        bot_mode_protocol: bool = true,
        environment_hint: String = "".to_owned(),
        coding_context: String = "auto".to_owned(),
        coding_instructions: String = "".to_owned(),
        verify_guidance: bool = true,
        max_verify_nudges: i64 = 3,
        verify_on_stop: bool = false,
        gateway_timeout_warning: i64 = 900,
        clarify_timeout: i64 = 90,
        gateway_notify_interval: i64 = 180,
        session_stall_timeout: i64 = 300,
        sanitizer_heal_escalation_threshold: i64 = 3,
        reconnect_attention_after: i64 = 7200,
        gateway_auto_continue_freshness: i64 = 3600,
        gateway_startup_restore_drain_timeout: i64 = 30,
        gateway_startup_warmup_timeout: i64 = 20,
        local_stream_stale_timeout: i64 = 900,
        stream_max_lifetime: i64 = 0,
        image_input_mode: String = "auto".to_owned(),
        disabled_toolsets: Vec<String> = Vec::new(),
        reasoning_overrides: Value = Value::Null,
        reasoning_echo: bool = false,
        turn_liveness: AgentTurnLivenessConfig = AgentTurnLivenessConfig::default(),
        personalities: Value = Value::Null,
        reasoning_effort: String = "medium".to_owned(),
    }
}

section! {
    TerminalConfig {
        backend: String = "local".to_owned(),
        modal_mode: String = "auto".to_owned(),
        degraded_mode: String = "warn".to_owned(),
        cwd: String = ".".to_owned(),
        temp_dir: String = "".to_owned(),
        font_family: String = "".to_owned(),
        timeout: i64 = 180,
        daemon_term_grace_seconds: f64 = 2.0,
        oneshot_completion_wait_seconds: f64 = 600.0,
        process_wait_auto_notify: bool = true,
        env_passthrough: Vec<String> = Vec::new(),
        client_env_passthrough: Vec<String> = Vec::new(),
        sync_back_max_bytes: i64 = 2147483648,
        home_mode: String = "auto".to_owned(),
        shell_init_files: Vec<String> = Vec::new(),
        auto_source_bashrc: bool = true,
        docker_image: String = "nousresearch/hermes-sandbox:desktop".to_owned(),
        docker_forward_env: Vec<String> = Vec::new(),
        docker_env: Value = Value::Null,
        modal_image: String = "nousresearch/hermes-sandbox:desktop".to_owned(),
        daytona_image: String = "nousresearch/hermes-sandbox:desktop".to_owned(),
        vercel_image: String = "vercel/sandbox/universal:latest".to_owned(),
        vercel_runtime: String = "".to_owned(),
        container_cpu: i64 = 1,
        container_memory: i64 = 5120,
        container_disk: i64 = 51200,
        container_persistent: bool = true,
        docker_volumes: Vec<String> = Vec::new(),
        docker_mount_cwd_to_workspace: bool = false,
        docker_network: bool = true,
        docker_extra_args: Vec<String> = Vec::new(),
        docker_shm_size: String = "1g".to_owned(),
        docker_run_as_host_user: bool = false,
        docker_snap_compat: bool = false,
        docker_shared_container_key: String = "".to_owned(),
        persistent_shell: bool = true,
        lifetime_seconds: i64 = 300,
    }
}

section! {
    WebConfig {
        backend: String = "".to_owned(),
        search_backend: String = "".to_owned(),
        extract_backend: String = "".to_owned(),
        extract_char_limit: i64 = 15000,
        keyless_fallback: bool = true,
        keyless_rescue: bool = true,
        provider_tier: Value = Value::Null,
        cache_enabled: bool = true,
        cache_ttl_minutes: i64 = 20,
        cache_exempt_hosts: Vec<String> = Vec::new(),
    }
}

section! {
    BrowserConfig {
        inactivity_timeout: i64 = 120,
        command_timeout: i64 = 30,
        headed: bool = false,
        allow_private_urls: bool = false,
        engine: String = "auto".to_owned(),
        executable_path: String = "".to_owned(),
        user_data_dir: String = "".to_owned(),
        chromium_args: Vec<String> = Vec::new(),
        auto_local_for_private_urls: bool = true,
        cloud_provider: String = "".to_owned(),
        cdp_url: String = "".to_owned(),
        use_real_profile: bool = false,
        real_profile_autoclose: bool = false,
        real_profile_pin: String = "".to_owned(),
        dialog_policy: String = "must_respond".to_owned(),
        dialog_timeout_s: i64 = 300,
        camofox: Value = Value::Null,
    }
}

section! {
    WorktreesConfig {
        archive_dirty: bool = true,
        archive_max_file_mb: i64 = 50,
        archive_retention_days: i64 = 30,
        max_total_gb: i64 = 0,
        install_state_retention_days: i64 = 14,
    }
}

section! {
    CheckpointsConfig {
        enabled: bool = false,
        max_snapshots: i64 = 20,
        max_total_size_mb: i64 = 500,
        max_file_size_mb: i64 = 10,
        auto_prune: bool = true,
        retention_days: i64 = 7,
        min_interval_hours: i64 = 24,
    }
}

section! {
    McpConfig {
        auto_reload_on_config_change: bool = true,
        discovery_concurrency: i64 = 4,
    }
}

section! {
    ToolOutputConfig {
        max_bytes: i64 = 50000,
        max_lines: i64 = 2000,
        max_line_length: i64 = 2000,
    }
}

section! {
    ToolLoopGuardrailsWarnAfterConfig {
        exact_failure: i64 = 2,
        same_tool_failure: i64 = 3,
        idempotent_no_progress: i64 = 2,
    }
}

section! {
    ToolLoopGuardrailsHardStopAfterConfig {
        exact_failure: i64 = 5,
        same_tool_failure: i64 = 8,
        idempotent_no_progress: i64 = 5,
    }
}

section! {
    ToolLoopGuardrailsLoopCapsConfig {
        max_web_searches: i64 = 50,
        max_subagents: i64 = 50,
    }
}

section! {
    ToolLoopGuardrailsConfig {
        warnings_enabled: bool = true,
        hard_stop_enabled: bool = false,
        non_interactive_hard_stop_enabled: bool = true,
        warn_after: ToolLoopGuardrailsWarnAfterConfig = ToolLoopGuardrailsWarnAfterConfig::default(),
        hard_stop_after: ToolLoopGuardrailsHardStopAfterConfig = ToolLoopGuardrailsHardStopAfterConfig::default(),
        loop_caps: ToolLoopGuardrailsLoopCapsConfig = ToolLoopGuardrailsLoopCapsConfig::default(),
    }
}

section! {
    CompressionConfig {
        enabled: bool = true,
        checkpoint_required: bool = false,
        progress_notices: bool = false,
        threshold: f64 = 0.5,
        threshold_tokens: Option<i64> = None,
        target_ratio: f64 = 0.2,
        tail_mode: String = "lean".to_owned(),
        protect_last_n: i64 = 20,
        min_tail_user_messages: i64 = 1,
        max_attempts: i64 = 3,
        proactive_prune_tokens: i64 = 0,
        proactive_prune_min_result_chars: i64 = 8000,
        proactive_prune_min_reclaim_tokens: i64 = 4096,
        micro_compact: bool = false,
        micro_compact_every_n_turns: i64 = 1,
        micro_compact_defrag_threshold_tokens: i64 = 2000,
        hygiene_hard_message_limit: i64 = 5000,
        hygiene_timeout_seconds: i64 = 30,
        hygiene_total_ceiling_seconds: i64 = 600,
        hygiene_failure_cooldown_seconds: i64 = 300,
        hygiene_max_turn_hold_seconds: i64 = 10,
        context_timeout_seconds: i64 = 120,
        context_total_ceiling_seconds: i64 = 600,
        protect_first_n: i64 = 3,
        abort_on_summary_failure: bool = false,
        codex_gpt55_autoraise: bool = true,
        codex_gpt55_autoraise_notice: bool = true,
        codex_app_server_auto: String = "native".to_owned(),
        codex_responses_native: bool = false,
        codex_responses_compact_threshold: Option<i64> = None,
        in_place: bool = true,
        model_thresholds: Value = Value::Null,
        idle_compact_after_seconds: i64 = 0,
        prepare_ahead: bool = false,
    }
}

section! {
    PromptCachingConfig {
        cache_ttl: String = "auto".to_owned(),
        route_ttl_ceilings: Value = Value::Null,
    }
}

section! {
    OpenrouterConfig {
        response_cache: bool = true,
        response_cache_ttl: i64 = 300,
        min_coding_score: f64 = 0.65,
    }
}

section! {
    BedrockDiscoveryConfig {
        enabled: bool = true,
        provider_filter: Vec<String> = Vec::new(),
        refresh_interval: i64 = 3600,
    }
}

section! {
    BedrockGuardrailConfig {
        guardrail_identifier: String = "".to_owned(),
        guardrail_version: String = "".to_owned(),
        stream_processing_mode: String = "async".to_owned(),
        trace: String = "disabled".to_owned(),
    }
}

section! {
    BedrockConfig {
        region: String = "".to_owned(),
        discovery: BedrockDiscoveryConfig = BedrockDiscoveryConfig::default(),
        guardrail: BedrockGuardrailConfig = BedrockGuardrailConfig::default(),
    }
}

section! {
    AuxiliaryVisionConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 120,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        download_timeout: i64 = 30,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryCompressionConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 120,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        no_progress_timeout: Value = Value::Null,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryApprovalConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 30,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryReviewConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        api_mode: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryMcpConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 30,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryTitleGenerationConfig {
        enabled: bool = true,
        model_upgrade_enabled: bool = true,
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        prefer_fast_model: bool = false,
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 30,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        language: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryMemoryQueryRewriteConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 8,
        extra_body: Value = Value::Null,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryTtsAudioTagsConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 30,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryVoiceChatConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 120,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "none".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryTriageSpecifierConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 120,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryKanbanDecomposerConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 180,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryProfileDescriberConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 60,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryGoalJudgeConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 60,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryGroupRouterConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 20,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryCuratorConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 600,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryMonitorConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 60,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryBackgroundReviewConfig {
        enabled: bool = true,
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 120,
        extra_body: Value = Value::Null,
        reasoning_effort: String = "".to_owned(),
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryMoaReferenceConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 900,
        extra_body: Value = Value::Null,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryMoaAggregatorConfig {
        provider: String = "auto".to_owned(),
        model: String = "".to_owned(),
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        timeout: i64 = 900,
        extra_body: Value = Value::Null,
        region: Option<String> = None,
        deployment: Option<String> = None,
        deployment_name: Option<String> = None,
        api_version: Option<String> = None,
        azure_api_version: Option<String> = None,
        auth_mode: Option<String> = None,
        credentials: Option<String> = None,
        credentials_path: Option<String> = None,
        credentials_file: Option<String> = None,
        profile: Option<String> = None,
        aws_profile: Option<String> = None,
        project_id: Option<String> = None,
        entra_scope: Option<String> = None,
    }
}

section! {
    AuxiliaryConfig {
        transient_retries: i64 = 2,
        free_only: bool = false,
        openrouter_model: String = "".to_owned(),
        stream_only_base_urls: Vec<String> = Vec::new(),
        vision: AuxiliaryVisionConfig = AuxiliaryVisionConfig::default(),
        compression: AuxiliaryCompressionConfig = AuxiliaryCompressionConfig::default(),
        approval: AuxiliaryApprovalConfig = AuxiliaryApprovalConfig::default(),
        review: AuxiliaryReviewConfig = AuxiliaryReviewConfig::default(),
        mcp: AuxiliaryMcpConfig = AuxiliaryMcpConfig::default(),
        title_generation: AuxiliaryTitleGenerationConfig = AuxiliaryTitleGenerationConfig::default(),
        memory_query_rewrite: AuxiliaryMemoryQueryRewriteConfig = AuxiliaryMemoryQueryRewriteConfig::default(),
        tts_audio_tags: AuxiliaryTtsAudioTagsConfig = AuxiliaryTtsAudioTagsConfig::default(),
        voice_chat: AuxiliaryVoiceChatConfig = AuxiliaryVoiceChatConfig::default(),
        triage_specifier: AuxiliaryTriageSpecifierConfig = AuxiliaryTriageSpecifierConfig::default(),
        kanban_decomposer: AuxiliaryKanbanDecomposerConfig = AuxiliaryKanbanDecomposerConfig::default(),
        profile_describer: AuxiliaryProfileDescriberConfig = AuxiliaryProfileDescriberConfig::default(),
        goal_judge: AuxiliaryGoalJudgeConfig = AuxiliaryGoalJudgeConfig::default(),
        group_router: AuxiliaryGroupRouterConfig = AuxiliaryGroupRouterConfig::default(),
        curator: AuxiliaryCuratorConfig = AuxiliaryCuratorConfig::default(),
        monitor: AuxiliaryMonitorConfig = AuxiliaryMonitorConfig::default(),
        background_review: AuxiliaryBackgroundReviewConfig = AuxiliaryBackgroundReviewConfig::default(),
        moa_reference: AuxiliaryMoaReferenceConfig = AuxiliaryMoaReferenceConfig::default(),
        moa_aggregator: AuxiliaryMoaAggregatorConfig = AuxiliaryMoaAggregatorConfig::default(),
    }
}

section! {
    DisplayUserMessagePreviewConfig {
        first_lines: i64 = 2,
        last_lines: i64 = 2,
    }
}

section! {
    DisplayPlatformsTelegramConfig {
        streaming: bool = true,
    }
}

section! {
    DisplayPlatformsDiscordConfig {
        streaming: bool = false,
    }
}

section! {
    DisplayPlatformsSlackConfig {
        streaming: bool = false,
    }
}

section! {
    DisplayPlatformsConfig {
        telegram: DisplayPlatformsTelegramConfig = DisplayPlatformsTelegramConfig::default(),
        discord: DisplayPlatformsDiscordConfig = DisplayPlatformsDiscordConfig::default(),
        slack: DisplayPlatformsSlackConfig = DisplayPlatformsSlackConfig::default(),
    }
}

section! {
    DisplayRuntimeFooterConfig {
        enabled: bool = false,
        fields: Vec<String> = vec!["model".to_owned(), "context_pct".to_owned(), "cwd".to_owned()],
    }
}

section! {
    DisplayStatusBarConfig {
        fields: Vec<String> = Vec::new(),
    }
}

section! {
    DisplayPetConfig {
        enabled: bool = false,
        slug: String = "".to_owned(),
        render_mode: String = "auto".to_owned(),
        scale: f64 = 0.33,
        unicode_cols: i64 = 0,
    }
}

section! {
    DisplayConfig {
        compact: bool = false,
        personality: String = "".to_owned(),
        resume_display: String = "full".to_owned(),
        resume_exchanges: i64 = 10,
        resume_max_user_chars: i64 = 300,
        resume_max_assistant_chars: i64 = 200,
        resume_max_assistant_lines: i64 = 3,
        resume_skip_tool_only: bool = true,
        busy_input_mode: String = "interrupt".to_owned(),
        busy_steer_ack_enabled: bool = true,
        cli_multiline_shortcuts: bool = true,
        interface: String = "cli".to_owned(),
        cli_layout: String = "modern".to_owned(),
        tui_native: bool = false,
        tui_auto_resume_recent: bool = false,
        resume_last_session: bool = true,
        tui_agents_nudge: bool = true,
        bell_on_complete: bool = false,
        bell_on_prompt: bool = false,
        program_status: bool = true,
        program_resume: bool = true,
        show_reasoning: bool = true,
        reasoning_full: bool = false,
        memory_notifications: String = "on".to_owned(),
        background_process_notifications: String = "concise".to_owned(),
        streaming: bool = false,
        timestamps: bool = false,
        timestamp_format: String = "%H:%M".to_owned(),
        final_response_markdown: String = "strip".to_owned(),
        persistent_output: bool = true,
        persistent_output_max_lines: i64 = 200,
        cli_rebuild_scrollback_on_redraw: bool = false,
        persist_prompts: bool = true,
        inline_diffs: bool = true,
        inline_images: String = "auto".to_owned(),
        file_mutation_verifier: bool = true,
        credits_notices: bool = true,
        turn_completion_explainer: bool = true,
        show_cost: bool = false,
        battery: bool = false,
        focus_view: bool = false,
        focus_saved_tool_progress: String = "all".to_owned(),
        skin: String = "default".to_owned(),
        language: String = "en".to_owned(),
        tui_status_indicator: String = "kaomoji".to_owned(),
        cli_refresh_interval: f64 = 1.0,
        vim_mode: bool = false,
        user_message_preview: DisplayUserMessagePreviewConfig = DisplayUserMessagePreviewConfig::default(),
        interim_assistant_messages: bool = true,
        suppress_warning_notifications: bool = false,
        show_commentary: bool = true,
        tool_progress_command: bool = false,
        tool_preview_length: i64 = 0,
        friendly_tool_labels: bool = true,
        turn_summary: bool = true,
        spinner_token_flow: bool = true,
        tool_progress_grouping: String = "accumulate".to_owned(),
        status_phrases: Value = Value::Null,
        reasoning_style: String = "code".to_owned(),
        ephemeral_system_ttl: i64 = 0,
        platforms: DisplayPlatformsConfig = DisplayPlatformsConfig::default(),
        runtime_footer: DisplayRuntimeFooterConfig = DisplayRuntimeFooterConfig::default(),
        status_bar: DisplayStatusBarConfig = DisplayStatusBarConfig::default(),
        pet: DisplayPetConfig = DisplayPetConfig::default(),
        busy_ack_detail: bool = true,
        cleanup_progress: bool = false,
        long_running_notifications: bool = true,
        tool_progress: String = "off".to_owned(),
    }
}

section! {
    WebappConfig {
        enabled: bool = false,
        host: String = "127.0.0.1".to_owned(),
        port: i64 = 9120,
        public_url: String = "".to_owned(),
    }
}

section! {
    DashboardOauthConfig {
        client_id: String = "".to_owned(),
        portal_url: String = "".to_owned(),
    }
}

section! {
    DashboardBasicAuthConfig {
        username: String = "".to_owned(),
        password_hash: String = "".to_owned(),
        password: String = "".to_owned(),
        secret: String = "".to_owned(),
        session_ttl_seconds: i64 = 0,
    }
}

section! {
    DashboardSessionTokenAuthConfig {
        enabled: bool = true,
    }
}

section! {
    DashboardDrainAuthConfig {
        scope: String = "drain".to_owned(),
        min_secret_chars: i64 = 43,
    }
}

section! {
    DashboardConfig {
        theme: String = "default".to_owned(),
        turn_isolation: bool = false,
        compute_host_heartbeat_secs: i64 = 15,
        compute_host_respawn_max: i64 = 3,
        show_token_analytics: bool = false,
        trusted_proxies: Vec<String> = Vec::new(),
        ws_ping_interval: f64 = 20.0,
        ws_ping_timeout: f64 = 20.0,
        ws_orphan_reap_grace_s: f64 = 20.0,
        ws_orphan_activity_stale_s: f64 = 600.0,
        startup_orphan_sweep: bool = true,
        oauth: DashboardOauthConfig = DashboardOauthConfig::default(),
        basic_auth: DashboardBasicAuthConfig = DashboardBasicAuthConfig::default(),
        session_token_auth: DashboardSessionTokenAuthConfig = DashboardSessionTokenAuthConfig::default(),
        drain_auth: DashboardDrainAuthConfig = DashboardDrainAuthConfig::default(),
        public_url: String = "".to_owned(),
    }
}

section! {
    PrivacyConfig {
        redact_pii: bool = false,
    }
}

section! {
    TtsStreamingConfig {
        min_len: i64 = 20,
    }
}

section! {
    TtsEdgeConfig {
        voice: String = "en-US-AriaNeural".to_owned(),
    }
}

section! {
    TtsElevenlabsConfig {
        voice_id: String = "pNInz6obpgDQGcFmaJgB".to_owned(),
        model_id: String = "eleven_multilingual_v2".to_owned(),
    }
}

section! {
    TtsOpenaiConfig {
        model: String = "gpt-4o-mini-tts".to_owned(),
        voice: String = "alloy".to_owned(),
        consent_attestation: String = "".to_owned(),
        pcm_sample_rate: i64 = 24000,
    }
}

section! {
    TtsGeminiConfig {
        model: String = "gemini-2.5-flash-preview-tts".to_owned(),
        voice: String = "Kore".to_owned(),
        audio_tags: bool = false,
        persona_prompt_file: String = "".to_owned(),
    }
}

section! {
    TtsXaiConfig {
        voice_id: String = "eve".to_owned(),
        language: String = "en".to_owned(),
        speed: f64 = 1.0,
        auto_speech_tags: bool = false,
        optimize_streaming_latency: i64 = 0,
        sample_rate: i64 = 24000,
        bit_rate: i64 = 128000,
    }
}

section! {
    TtsMistralConfig {
        model: String = "voxtral-mini-tts-2603".to_owned(),
        voice_id: String = "c69964a6-ab8b-4f8a-9465-ec0925096ec8".to_owned(),
    }
}

section! {
    TtsMinimaxConfig {
        model: String = "speech-02-hd".to_owned(),
        voice_id: String = "English_expressive_narrator".to_owned(),
    }
}

section! {
    TtsKittenttsConfig {
        model: String = "KittenML/kitten-tts-nano-0.8-int8".to_owned(),
        voice: String = "Jasper".to_owned(),
    }
}

section! {
    TtsNeuttsConfig {
        ref_audio: String = "".to_owned(),
        ref_text: String = "".to_owned(),
        model: String = "neuphonic/neutts-air-q4-gguf".to_owned(),
        device: String = "cpu".to_owned(),
    }
}

section! {
    TtsPiperConfig {
        voice: String = "en_US-lessac-medium".to_owned(),
    }
}

section! {
    TtsDeepinfraConfig {
        model: String = "".to_owned(),
        voice: String = "default".to_owned(),
    }
}

section! {
    TtsConfig {
        provider: String = "edge".to_owned(),
        keep_warm_seconds: i64 = 60,
        streaming: TtsStreamingConfig = TtsStreamingConfig::default(),
        edge: TtsEdgeConfig = TtsEdgeConfig::default(),
        elevenlabs: TtsElevenlabsConfig = TtsElevenlabsConfig::default(),
        openai: TtsOpenaiConfig = TtsOpenaiConfig::default(),
        gemini: TtsGeminiConfig = TtsGeminiConfig::default(),
        xai: TtsXaiConfig = TtsXaiConfig::default(),
        mistral: TtsMistralConfig = TtsMistralConfig::default(),
        minimax: TtsMinimaxConfig = TtsMinimaxConfig::default(),
        kittentts: TtsKittenttsConfig = TtsKittenttsConfig::default(),
        neutts: TtsNeuttsConfig = TtsNeuttsConfig::default(),
        piper: TtsPiperConfig = TtsPiperConfig::default(),
        deepinfra: TtsDeepinfraConfig = TtsDeepinfraConfig::default(),
    }
}

section! {
    SttLocalConfig {
        model: String = "base".to_owned(),
        language: String = "".to_owned(),
        initial_prompt: String = "".to_owned(),
        vad: bool = true,
        vad_min_silence_ms: i64 = 500,
        no_speech_prob_threshold: f64 = 0.6,
        logprob_threshold: f64 = -1.0,
        unload_after_idle_seconds: i64 = 0,
    }
}

section! {
    SttGroqConfig {
        model: String = "whisper-large-v3-turbo".to_owned(),
        language: String = "".to_owned(),
    }
}

section! {
    SttOpenaiConfig {
        model: String = "whisper-1".to_owned(),
        streaming_model: String = "gpt-live-transcribe".to_owned(),
        language: String = "".to_owned(),
        timeout: i64 = 60,
        max_retries: i64 = 1,
    }
}

section! {
    SttMistralConfig {
        model: String = "voxtral-mini-latest".to_owned(),
        language: String = "".to_owned(),
    }
}

section! {
    SttXaiConfig {
        model: String = "".to_owned(),
        language: String = "".to_owned(),
    }
}

section! {
    SttElevenlabsConfig {
        model_id: String = "scribe_v2".to_owned(),
        language_code: String = "".to_owned(),
        tag_audio_events: bool = false,
        diarize: bool = false,
    }
}

section! {
    SttDeepinfraConfig {
        model: String = "".to_owned(),
    }
}

section! {
    SttConfig {
        enabled: bool = true,
        echo_transcripts: bool = true,
        language: String = "en".to_owned(),
        streaming: bool = false,
        cloud_trim_silence: bool = true,
        cloud_trim_threshold_db: i64 = -40,
        cloud_trim_keep_ms: i64 = 300,
        local: SttLocalConfig = SttLocalConfig::default(),
        groq: SttGroqConfig = SttGroqConfig::default(),
        openai: SttOpenaiConfig = SttOpenaiConfig::default(),
        mistral: SttMistralConfig = SttMistralConfig::default(),
        xai: SttXaiConfig = SttXaiConfig::default(),
        elevenlabs: SttElevenlabsConfig = SttElevenlabsConfig::default(),
        deepinfra: SttDeepinfraConfig = SttDeepinfraConfig::default(),
        prompt: String = "Hermes, Teknium, Nous Research, kanban".to_owned(),
        provider: String = "local".to_owned(),
        providers: Value = Value::Null,
    }
}

section! {
    VoiceGptLiveConfig {
        model: String = "gpt-live-1".to_owned(),
        voice: String = "marin".to_owned(),
        instructions: String = "".to_owned(),
    }
}

section! {
    VoiceConfig {
        voice_chat_mode: String = "chained".to_owned(),
        gpt_live: VoiceGptLiveConfig = VoiceGptLiveConfig::default(),
        record_key: String = "ctrl+b".to_owned(),
        submit_mode: String = "direct".to_owned(),
        max_recording_seconds: i64 = 120,
        auto_tts: bool = false,
        auto_tts_mode: String = "all".to_owned(),
        client_direct: bool = true,
        beep_enabled: bool = true,
        beep_volume: f64 = 0.3,
        thinking_sound: bool = true,
        silence_threshold: i64 = 200,
        silence_duration: f64 = 3.0,
        barge_in: bool = true,
        barge_in_grace_seconds: f64 = 0.5,
        barge_in_threshold_multiplier: f64 = 3.0,
        stop_phrases: Vec<String> = vec!["stop".to_owned()],
    }
}

section! {
    VisionConfig {
        embed_target_bytes: i64 = 262144,
        max_calls_per_image: Option<i64> = None,
        replay_recent_images: i64 = 3,
    }
}

section! {
    WakeWordOpenwakewordConfig {
        model: String = "hey_hermes".to_owned(),
    }
}

section! {
    WakeWordSherpaConfig {
        model_dir: String = "".to_owned(),
    }
}

section! {
    WakeWordPorcupineConfig {
        keyword: String = "jarvis".to_owned(),
    }
}

section! {
    WakeWordConfig {
        enabled: bool = false,
        surface: String = "auto".to_owned(),
        input_device: Value = Value::Null,
        capture: String = "auto".to_owned(),
        provider: String = "auto".to_owned(),
        phrase: String = "hey hermes".to_owned(),
        sensitivity: f64 = 0.6,
        confirmation_frames: i64 = 3,
        start_new_session: bool = true,
        profile_routing: bool = true,
        openwakeword: WakeWordOpenwakewordConfig = WakeWordOpenwakewordConfig::default(),
        sherpa: WakeWordSherpaConfig = WakeWordSherpaConfig::default(),
        porcupine: WakeWordPorcupineConfig = WakeWordPorcupineConfig::default(),
    }
}

section! {
    HumanDelayConfig {
        mode: String = "off".to_owned(),
        min_ms: i64 = 800,
        max_ms: i64 = 2500,
    }
}

section! {
    ContextMemoryTrimConfig {
        enabled: bool = true,
        cooldown_seconds: f64 = 60.0,
        log_every_n: i64 = 1,
        info_log_min_delta_mb: f64 = 0.0,
    }
}

section! {
    ContextConfig {
        engine: String = "compressor".to_owned(),
        memory_trim: ContextMemoryTrimConfig = ContextMemoryTrimConfig::default(),
    }
}

section! {
    MemoryConfig {
        memory_enabled: bool = true,
        user_profile_enabled: bool = true,
        prefetch_spill_enabled: bool = false,
        write_approval: bool = false,
        memory_char_limit: i64 = 2200,
        user_char_limit: i64 = 1375,
        nudge_interval: i64 = 10,
        provider: String = "".to_owned(),
    }
}

section! {
    DelegationConfig {
        backend: String = "default".to_owned(),
        backends: Value = Value::Null,
        model: String = "".to_owned(),
        provider: String = "".to_owned(),
        fallback_providers: Value = Value::Null,
        base_url: String = "".to_owned(),
        api_key: String = "".to_owned(),
        api_mode: String = "".to_owned(),
        request_overrides: Value = Value::Null,
        compression_threshold_tokens: i64 = 0,
        inherit_mcp_toolsets: bool = true,
        max_iterations: i64 = 250,
        max_summary_chars: i64 = 24000,
        child_timeout_seconds: i64 = 0,
        reasoning_effort: String = "".to_owned(),
        max_concurrent_children: i64 = 10,
        prefix_stagger_seconds: i64 = 0,
        independent_completions: bool = false,
        gateway_mode: String = "auto".to_owned(),
        max_spawn_depth: i64 = 1,
        orchestrator_enabled: bool = true,
        oneshot_max_children: i64 = 2,
        subagent_auto_approve: bool = false,
        surface_child_process_notifications: bool = false,
        resumable_ttl_hours: i64 = 48,
        max_resumable: i64 = 32,
        auto_resume: bool = false,
        auto_resume_deadline_minutes: i64 = 360,
    }
}

section! {
    GoalsConfig {
        max_turns: i64 = 20,
    }
}

section! {
    LoopsConfig {
        min_interval_seconds: i64 = 30,
        max_ticks: i64 = 100,
        self_paced_floor_seconds: i64 = 60,
        self_paced_ceiling_seconds: i64 = 900,
    }
}

section! {
    MoaConfig {
        default_preset: String = "default".to_owned(),
        active_preset: String = "".to_owned(),
        save_traces: bool = false,
        trace_dir: String = "".to_owned(),
        privacy_filter: String = "".to_owned(),
        presets: Value = Value::Null,
    }
}

section! {
    SkillsConfig {
        external_dirs: Vec<String> = Vec::new(),
        index_desc_limit: i64 = 60,
        create_dir: String = "".to_owned(),
        project_discovery: bool = true,
        trusted_project_dirs: Vec<String> = Vec::new(),
        auto_load: Vec<String> = Vec::new(),
        template_vars: bool = true,
        inline_shell: bool = false,
        inline_shell_timeout: i64 = 10,
        guard_agent_created: bool = false,
        tier1_advisory: bool = true,
        write_approval: bool = false,
        ledger: bool = true,
        ledger_max_bytes: i64 = 5242880,
        creation_nudge_interval: i64 = 15,
    }
}

section! {
    CuratorBackupConfig {
        enabled: bool = true,
        keep: i64 = 2,
    }
}

section! {
    CuratorConfig {
        enabled: bool = true,
        interval_hours: i64 = 168,
        min_idle_hours: i64 = 2,
        stale_after_days: i64 = 14,
        archive_after_days: i64 = 30,
        consolidate: bool = false,
        prune_builtins: bool = false,
        archive_ttl_days: i64 = 0,
        backup: CuratorBackupConfig = CuratorBackupConfig::default(),
    }
}

section! {
    SlackConfig {
        require_mention: bool = true,
        free_response_channels: String = "".to_owned(),
        allowed_channels: String = "".to_owned(),
        require_mention_channels: String = "".to_owned(),
        ignore_other_user_mentions: bool = false,
        thread_require_mention: bool = false,
        channel_prompts: Value = Value::Null,
    }
}

section! {
    DiscordMissedMessageBackfillConfig {
        enabled: bool = false,
        channels: String = "".to_owned(),
        window_seconds: i64 = 21600,
        limit: i64 = 100,
        max_dispatches: i64 = 10,
        max_attempts: i64 = 3,
    }
}

section! {
    DiscordVoiceFxConfig {
        enabled: bool = false,
        ambient_enabled: bool = true,
        ambient_path: String = "".to_owned(),
        ambient_gain: f64 = 0.18,
        duck_gain: f64 = 0.06,
        speech_gain: f64 = 1.0,
        ack_enabled: bool = true,
        ack_phrases: Vec<String> = vec!["Let me look into that.".to_owned(), "One moment.".to_owned(), "Checking on that now.".to_owned(), "Give me a sec.".to_owned(), "On it.".to_owned()],
    }
}

section! {
    DiscordConfig {
        require_mention: bool = true,
        free_response_channels: String = "".to_owned(),
        allowed_channels: String = "".to_owned(),
        auto_thread: bool = true,
        free_response_auto_thread: bool = false,
        thread_require_mention: bool = false,
        bots_require_inline_mention: bool = true,
        history_backfill: bool = true,
        history_backfill_limit: i64 = 50,
        missed_message_backfill: DiscordMissedMessageBackfillConfig = DiscordMissedMessageBackfillConfig::default(),
        reactions: bool = true,
        websocket_liveness_interval_seconds: i64 = 15,
        websocket_liveness_failure_threshold: i64 = 2,
        websocket_heartbeat_ack_max_age_seconds: i64 = 60,
        websocket_max_latency_seconds: i64 = 30,
        websocket_event_max_silence_seconds: i64 = 14400,
        channel_prompts: Value = Value::Null,
        dm_role_auth_guild: String = "".to_owned(),
        server_actions: String = "".to_owned(),
        allow_any_attachment: bool = false,
        max_attachment_bytes: i64 = 33554432,
        approval_mentions: bool = false,
        voice_channel_inactivity_timeout_seconds: i64 = 300,
        voice_playback_timeout_seconds: i64 = 120,
        voice_fx: DiscordVoiceFxConfig = DiscordVoiceFxConfig::default(),
    }
}

section! {
    TelegramExtraConfig {
        rich_messages: bool = false,
        rich_drafts: bool = false,
        plain_drafts: bool = false,
        allow_cjk_rich_messages: bool = false,
        dm_topic_auto_transfer: bool = false,
    }
}

section! {
    TelegramConfig {
        reactions: bool = false,
        channel_prompts: Value = Value::Null,
        allowed_chats: String = "".to_owned(),
        extra: TelegramExtraConfig = TelegramExtraConfig::default(),
    }
}

section! {
    MattermostConfig {
        require_mention: bool = true,
        free_response_channels: String = "".to_owned(),
        allowed_channels: String = "".to_owned(),
        channel_prompts: Value = Value::Null,
    }
}

section! {
    MatrixConfig {
        require_mention: bool = true,
        free_response_rooms: String = "".to_owned(),
        allowed_rooms: String = "".to_owned(),
    }
}

section! {
    ApprovalsConfig {
        mode: String = "smart".to_owned(),
        timeout: i64 = 300,
        discord_prompt_timeout: i64 = 300,
        cron_mode: String = "deny".to_owned(),
        single_query_mode: String = "deny".to_owned(),
        unattended_mode: String = "deny".to_owned(),
        smart_policy: String = "".to_owned(),
        denial_breaker_threshold: i64 = 3,
        deny: Vec<String> = Vec::new(),
        approvers: Vec<String> = vec!["*".to_owned()],
        approvers_only: bool = false,
        mcp_reload_confirm: bool = true,
        destructive_slash_confirm: bool = true,
    }
}

section! {
    PluginsHostConfig {
        launcher: Vec<String> = Vec::new(),
    }
}

section! {
    PluginsConfig {
        clone_timeout_seconds: i64 = 300,
        hook_callback_timeout: i64 = 30,
        load_timeout_seconds: i64 = 10,
        auto_update_check_hours: i64 = 24,
        auto_apply: bool = false,
        scan_on_install: bool = true,
        isolation: String = "in_process".to_owned(),
        host: PluginsHostConfig = PluginsHostConfig::default(),
    }
}

section! {
    AuthConfig {
        adopt_external_logins: bool = true,
        codex_login_flow: String = "device_code".to_owned(),
    }
}

section! {
    SecurityApprovalConfig {
        transport: String = "builtin".to_owned(),
        transport_fallback: String = "deny".to_owned(),
    }
}

section! {
    SecurityWebsiteBlocklistConfig {
        enabled: bool = false,
        domains: Vec<String> = Vec::new(),
        shared_files: Vec<String> = Vec::new(),
    }
}

section! {
    SecurityConfig {
        allow_private_urls: bool = false,
        fake_ip_ranges: Vec<String> = Vec::new(),
        redact_secrets: bool = true,
        redact_phone_numbers: bool = true,
        allow_data_training_tiers_noninteractive: bool = false,
        approval: SecurityApprovalConfig = SecurityApprovalConfig::default(),
        protected_instruction_files: bool = true,
        protected_instruction_extra_patterns: Vec<String> = Vec::new(),
        website_blocklist: SecurityWebsiteBlocklistConfig = SecurityWebsiteBlocklistConfig::default(),
        acked_advisories: Vec<String> = Vec::new(),
        allow_lazy_installs: bool = true,
    }
}

section! {
    CronChronosConfig {
        portal_url: String = "https://portal.nousresearch.com".to_owned(),
        callback_url: String = "".to_owned(),
        expected_audience: String = "".to_owned(),
        nas_jwks_url: String = "".to_owned(),
    }
}

section! {
    CronDeliveryConfig {
        notify: bool = true,
    }
}

section! {
    CronConfig {
        catch_up_missed: bool = true,
        allow_agent_scheduling: bool = false,
        preflight: bool = true,
        model: String = "".to_owned(),
        model_provider: String = "".to_owned(),
        provider: String = "".to_owned(),
        chronos: CronChronosConfig = CronChronosConfig::default(),
        wrap_response: bool = true,
        delivery: CronDeliveryConfig = CronDeliveryConfig::default(),
        mirror_delivery: bool = false,
        max_parallel_jobs: Option<i64> = None,
        output_retention: i64 = 50,
        script_timeout_seconds: i64 = 3600,
        session_db_timeout_seconds: i64 = 10,
        media_send_timeout_seconds: i64 = 300,
        require_restart_safe_scope: bool = false,
        failure_repeat_alert_hours: i64 = 6,
    }
}

section! {
    KanbanConfig {
        auto_subscribe_on_create: bool = true,
        notify_in_gateway: bool = true,
        dispatch_in_gateway: bool = true,
        review_dispatch: bool = true,
        dispatch_interval_seconds: i64 = 60,
        failure_limit: i64 = 2,
        worker_log_rotate_bytes: i64 = 2097152,
        worker_log_backup_count: i64 = 1,
        orchestrator_profile: String = "".to_owned(),
        default_assignee: String = "".to_owned(),
        max_in_progress: Option<i64> = None,
        max_in_progress_per_profile: Option<i64> = None,
        dispatch_profiles: Value = Value::Null,
        auto_decompose: bool = true,
        auto_decompose_per_tick: i64 = 3,
        dispatch_stale_timeout_seconds: i64 = 14400,
        reconcile_orphans: bool = true,
        done_sub_retention_days: i64 = 30,
    }
}

section! {
    BotModeConfig {
        envelope_ttl_seconds: i64 = 900,
        turn_wait_seconds: i64 = 120,
    }
}

section! {
    CodeExecutionConfig {
        mode: String = "project".to_owned(),
        kernel_idle_timeout: i64 = 1800,
        max_session_kernels: i64 = 4,
        max_tool_calls: i64 = 50,
        timeout: Value = Value::Null,
    }
}

section! {
    ToolsToolSearchConfig {
        enabled: String = "auto".to_owned(),
        threshold_pct: i64 = 5,
        search_default_limit: i64 = 5,
        max_search_limit: i64 = 25,
        listing: String = "auto".to_owned(),
        listing_max_tokens: i64 = 4000,
        defer: Vec<String> = vec!["computer_use".to_owned(), "session_search".to_owned(), "image_generate".to_owned(), "todo_list".to_owned(), "process_manage".to_owned(), "cronjob_manage".to_owned(), "browser_vault".to_owned(), "text_to_speech".to_owned(), "manage_connections".to_owned(), "drive_preview".to_owned(), "gui_tour".to_owned(), "desktop_preview".to_owned(), "annotate_preview".to_owned(), "manage_catalog".to_owned(), "show_tip".to_owned(), "desktop_project".to_owned(), "close_terminal".to_owned(), "set_theme".to_owned(), "read_terminal".to_owned(), "read_window_below".to_owned(), "focus_pane".to_owned()],
    }
}

section! {
    ToolsConnectorsConfig {
        enabled: bool = true,
    }
}

section! {
    ToolsConfig {
        tool_search: ToolsToolSearchConfig = ToolsToolSearchConfig::default(),
        connectors: ToolsConnectorsConfig = ToolsConnectorsConfig::default(),
    }
}

section! {
    LoggingConfig {
        level: String = "INFO".to_owned(),
        max_size_mb: i64 = 5,
        backup_count: i64 = 3,
    }
}

section! {
    ModelCatalogConfig {
        enabled: bool = true,
        url: String = "https://hermes-agent.nousresearch.com/docs/api/model-catalog.json".to_owned(),
        ttl_minutes: i64 = 20,
        providers: Value = Value::Null,
    }
}

section! {
    ModelsDevConfig {
        url: String = "".to_owned(),
    }
}

section! {
    NetworkConfig {
        force_ipv4: bool = false,
    }
}

section! {
    MonitoringGatewayHealthExportConfig {
        enabled: bool = false,
        metrics_enabled: bool = true,
        diagnostic_events_enabled: bool = true,
        warning_error_events_enabled: bool = true,
        export_interval_seconds: i64 = 60,
        logs_export_interval_seconds: i64 = 5,
        resource_attributes: Value = Value::Null,
    }
}

section! {
    MonitoringExportOtlpConfig {
        enabled: bool = false,
        endpoint: String = "".to_owned(),
        headers_env: Value = Value::Null,
    }
}

section! {
    MonitoringExportConfig {
        otlp: MonitoringExportOtlpConfig = MonitoringExportOtlpConfig::default(),
    }
}

section! {
    MonitoringConfig {
        install_id: String = "".to_owned(),
        gateway_health_export: MonitoringGatewayHealthExportConfig = MonitoringGatewayHealthExportConfig::default(),
        export: MonitoringExportConfig = MonitoringExportConfig::default(),
    }
}

section! {
    HostedRoomsDiscussionConfig {
        max_rounds: i64 = 3,
        max_messages: i64 = 10,
    }
}

section! {
    HostedRoomsConfig {
        discussion: HostedRoomsDiscussionConfig = HostedRoomsDiscussionConfig::default(),
    }
}

section! {
    GatewayBotLoopGuardConfig {
        enabled: bool = true,
        max_events: i64 = 20,
        window_seconds: i64 = 300,
        cooldown_seconds: i64 = 600,
        max_hops: i64 = 4,
        bot_replies_expect_reply: bool = false,
    }
}

section! {
    GatewayScaleToZeroConfig {
        idle_timeout_minutes: i64 = 2,
    }
}

section! {
    GatewayRestartLoopGuardConfig {
        max_restarts: i64 = 3,
        window_seconds: i64 = 60,
        max_gap_seconds: i64 = 300,
    }
}

section! {
    GatewayRespawnStormConfig {
        max_starts: i64 = 5,
        window_seconds: i64 = 120,
    }
}

section! {
    GatewayMessageTimestampsConfig {
        enabled: bool = false,
    }
}

section! {
    GatewayApiServerConfig {
        max_concurrent_runs: i64 = 10,
        history_tool_output_max_chars: i64 = 0,
    }
}

section! {
    GatewayConfig {
        unmanaged_idle_exit_seconds: i64 = 600,
        signal_interrupt_grace_timeout: i64 = 1,
        service_install_choice: Value = Value::Null,
        delivery_ledger: bool = true,
        platform_connect_timeout: i64 = 30,
        loop_watchdog: bool = true,
        loop_watchdog_probe_interval_s: f64 = 30.0,
        loop_watchdog_probe_timeout_s: f64 = 10.0,
        loop_watchdog_max_strikes: i64 = 3,
        sessiondb_loop_guard: String = "off".to_owned(),
        allow_all_users: bool = false,
        bot_loop_guard: GatewayBotLoopGuardConfig = GatewayBotLoopGuardConfig::default(),
        startup_watchdog: bool = true,
        startup_watchdog_timeout_seconds: i64 = 300,
        write_sessions_json: bool = true,
        multiplex_profiles: bool = true,
        auto_multiplex_migration: bool = true,
        profile_routes: Vec<String> = Vec::new(),
        scale_to_zero: GatewayScaleToZeroConfig = GatewayScaleToZeroConfig::default(),
        restart_loop_guard: GatewayRestartLoopGuardConfig = GatewayRestartLoopGuardConfig::default(),
        respawn_storm: GatewayRespawnStormConfig = GatewayRespawnStormConfig::default(),
        message_timestamps: GatewayMessageTimestampsConfig = GatewayMessageTimestampsConfig::default(),
        max_inbound_media_bytes: i64 = 134217728,
        trust_env: bool = true,
        strict: bool = false,
        media_delivery_allow_dirs: Vec<String> = Vec::new(),
        trust_recent_files: bool = true,
        trust_recent_files_seconds: i64 = 600,
        api_server: GatewayApiServerConfig = GatewayApiServerConfig::default(),
    }
}

section! {
    StreamingConfig {
        enabled: bool = false,
        transport: String = "auto".to_owned(),
        edit_interval: f64 = 0.8,
        buffer_threshold: i64 = 24,
        cursor: String = " \u{2589}".to_owned(),
        fresh_final_after_seconds: f64 = 0.0,
    }
}

section! {
    SessionsConfig {
        auto_prune: bool = false,
        retention_days: i64 = 90,
        auto_archive: bool = false,
        auto_archive_days: i64 = 3,
        show_subagents: bool = false,
        vacuum_after_prune: bool = true,
        min_vacuum_interval_days: i64 = 30,
        min_interval_hours: i64 = 24,
        fts_optimize_notice: String = "advise".to_owned(),
        search_slow_ms: i64 = 1000,
        max_resume_messages: i64 = 20000,
        max_export_messages: i64 = 20000,
        orphan_end_grace_s: f64 = 300.0,
    }
}

section! {
    OnboardingConfig {
        seen: Value = Value::Null,
        profile_build: String = "ask".to_owned(),
        run: Value = Value::Null,
        step: Value = Value::Null,
    }
}

section! {
    TelemetrySharedMetricsConfig {
        enabled: bool = false,
        send: bool = false,
        endpoint: String = "https://telemetry.nousresearch.com/v1/telemetry".to_owned(),
    }
}

section! {
    TelemetryConfig {
        shared_metrics: TelemetrySharedMetricsConfig = TelemetrySharedMetricsConfig::default(),
    }
}

section! {
    DoctorConfig {
        live_probe_timeout: i64 = 10,
    }
}

section! {
    UpdatesConfig {
        check: bool = true,
        pre_update_backup: String = "quick".to_owned(),
        backup_keep: i64 = 5,
        non_interactive_local_changes: String = "stash".to_owned(),
        auto_switch_parked_branch: bool = true,
        parked_branch_strategy: String = "switch".to_owned(),
        refresh_cua_driver: bool = true,
    }
}

section! {
    LspConfig {
        enabled: bool = true,
        wait_mode: String = "document".to_owned(),
        wait_timeout: f64 = 5.0,
        warmup_timeout: f64 = 0.0,
        broken_retry_seconds: f64 = 0.0,
        exclude_roots: Vec<String> = Vec::new(),
        trusted_workspaces: Vec<String> = Vec::new(),
        install_strategy: String = "auto".to_owned(),
        package_manager: String = "npm".to_owned(),
        idle_timeout: f64 = 600.0,
        servers: Value = Value::Null,
    }
}

section! {
    XSearchConfig {
        model: String = "grok-4.5".to_owned(),
        reasoning_effort: Value = Value::Null,
        timeout_seconds: i64 = 180,
        retries: i64 = 2,
    }
}

section! {
    VaultOnepasswordConfig {
        enabled: bool = true,
        account: String = "".to_owned(),
        binary_path: String = "".to_owned(),
        service_account_token_env: String = "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
    }
}

section! {
    VaultBitwardenConfig {
        enabled: bool = true,
        binary_path: String = "".to_owned(),
    }
}

section! {
    VaultConfig {
        key_storage: String = "file".to_owned(),
        onepassword: VaultOnepasswordConfig = VaultOnepasswordConfig::default(),
        bitwarden: VaultBitwardenConfig = VaultBitwardenConfig::default(),
    }
}

section! {
    SecretsBitwardenEncryptedCacheConfig {
        enabled: bool = false,
        max_stale_seconds: i64 = 0,
    }
}

section! {
    SecretsBitwardenConfig {
        enabled: bool = false,
        access_token_env: String = "BWS_ACCESS_TOKEN".to_owned(),
        binary_path: String = "".to_owned(),
        project_id: String = "".to_owned(),
        cache_ttl_seconds: i64 = 300,
        encrypted_cache: SecretsBitwardenEncryptedCacheConfig = SecretsBitwardenEncryptedCacheConfig::default(),
        override_existing: bool = true,
        auto_install: bool = true,
        server_url: String = "".to_owned(),
    }
}

section! {
    SecretsOnepasswordConfig {
        enabled: bool = false,
        env: Value = Value::Null,
        account: String = "".to_owned(),
        service_account_token_env: String = "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
        binary_path: String = "".to_owned(),
        cache_ttl_seconds: i64 = 300,
        override_existing: bool = true,
    }
}

section! {
    SecretsConfig {
        bitwarden: SecretsBitwardenConfig = SecretsBitwardenConfig::default(),
        onepassword: SecretsOnepasswordConfig = SecretsOnepasswordConfig::default(),
    }
}

section! {
    BotDesktopConfig {
        geometry: String = "1440x900".to_owned(),
        auto_start: bool = false,
        min_free_memory_mb: i64 = 1536,
        idle_stop_minutes: i64 = 30,
        placement: String = "auto".to_owned(),
    }
}

section! {
    ComputerUseConfig {
        cua_telemetry: bool = false,
        autostart: bool = false,
        native_wayland: bool = false,
        max_image_dimension: i64 = 1456,
        capture_after_mode: String = "som".to_owned(),
        ax_max_elements: i64 = 200,
        no_overlay: Value = Value::Null,
        permission_mode: String = "standard".to_owned(),
        capability_manifest: String = "".to_owned(),
        allow_unsigned_driver: bool = false,
    }
}

section! {
    ProxyConfig {
        enabled: bool = false,
        tunnel_port: i64 = 9090,
        auto_install: bool = true,
        credential_source: String = "env".to_owned(),
        enforce_on_docker: bool = true,
        allow_env_fallback: bool = false,
        upstream_deny_cidrs: Value = Value::Null,
        extra_allowed_hosts: Vec<String> = Vec::new(),
    }
}

section! {
    DesktopAutoContinueConfig {
        enabled: bool = true,
        freshness_minutes: i64 = 15,
        max_attempts: i64 = 2,
    }
}

section! {
    DesktopConfig {
        font_family: String = "".to_owned(),
        repo_scan_enabled: bool = true,
        repo_scan_roots: Vec<String> = Vec::new(),
        repo_scan_exclude_paths: Vec<String> = Vec::new(),
        electron_flags: Vec<String> = Vec::new(),
        renderer_max_old_space_mb: i64 = 0,
        ozone_platform_hint: String = "auto".to_owned(),
        disable_gpu: String = "auto".to_owned(),
        password_store: String = "auto".to_owned(),
        renderer_accessibility: bool = true,
        manage_launcher_entry: bool = true,
        macos_signing_identity: String = "".to_owned(),
        ssh_path: String = "".to_owned(),
        auto_continue: DesktopAutoContinueConfig = DesktopAutoContinueConfig::default(),
    }
}

section! {
    NousConfig {
        keepalive_interval_seconds: i64 = 900,
        anthropic_wire: String = "chat".to_owned(),
        guest: bool = true,
    }
}

section! {
    VertexConfig {
        project_id: String = "".to_owned(),
        region: String = "global".to_owned(),
    }
}

section! {
    LocalRuntimeConfig {
        enabled: bool = false,
        backend: String = "auto".to_owned(),
        models_max: i64 = 4,
        port: i64 = 0,
        detect_ports: Vec<String> = Vec::new(),
    }
}

section! {
    Config {
        model: ModelSection = ModelSection::default(),
        providers: Value = Value::Null,
        fallback_providers: Vec<String> = Vec::new(),
        fallback: FallbackConfig = FallbackConfig::default(),
        credential_pool_strategies: Value = Value::Null,
        toolsets: Vec<String> = vec!["hermes-cli".to_owned()],
        database: DatabaseConfig = DatabaseConfig::default(),
        runtime: RuntimeConfig = RuntimeConfig::default(),
        max_concurrent_sessions: Option<i64> = None,
        max_live_sessions: i64 = 16,
        session: SessionConfig = SessionConfig::default(),
        attachments: AttachmentsConfig = AttachmentsConfig::default(),
        agent: AgentConfig = AgentConfig::default(),
        terminal: TerminalConfig = TerminalConfig::default(),
        web: WebConfig = WebConfig::default(),
        browser: BrowserConfig = BrowserConfig::default(),
        worktrees: WorktreesConfig = WorktreesConfig::default(),
        checkpoints: CheckpointsConfig = CheckpointsConfig::default(),
        context_file_max_chars: Option<i64> = None,
        context_file_read_timeout: f64 = 5.0,
        file_read_max_chars: i64 = 100000,
        mcp_discovery_timeout: f64 = 1.5,
        mcp_single_query_discovery_timeout: f64 = 15.0,
        mcp: McpConfig = McpConfig::default(),
        tool_output: ToolOutputConfig = ToolOutputConfig::default(),
        tool_loop_guardrails: ToolLoopGuardrailsConfig = ToolLoopGuardrailsConfig::default(),
        compression: CompressionConfig = CompressionConfig::default(),
        prompt_caching: PromptCachingConfig = PromptCachingConfig::default(),
        openrouter: OpenrouterConfig = OpenrouterConfig::default(),
        bedrock: BedrockConfig = BedrockConfig::default(),
        auxiliary: AuxiliaryConfig = AuxiliaryConfig::default(),
        display: DisplayConfig = DisplayConfig::default(),
        webapp: WebappConfig = WebappConfig::default(),
        dashboard: DashboardConfig = DashboardConfig::default(),
        privacy: PrivacyConfig = PrivacyConfig::default(),
        tts: TtsConfig = TtsConfig::default(),
        stt: SttConfig = SttConfig::default(),
        voice: VoiceConfig = VoiceConfig::default(),
        vision: VisionConfig = VisionConfig::default(),
        wake_word: WakeWordConfig = WakeWordConfig::default(),
        human_delay: HumanDelayConfig = HumanDelayConfig::default(),
        context: ContextConfig = ContextConfig::default(),
        memory: MemoryConfig = MemoryConfig::default(),
        delegation: DelegationConfig = DelegationConfig::default(),
        prefill_messages_file: String = "".to_owned(),
        goals: GoalsConfig = GoalsConfig::default(),
        loops: LoopsConfig = LoopsConfig::default(),
        moa: MoaConfig = MoaConfig::default(),
        skills: SkillsConfig = SkillsConfig::default(),
        curator: CuratorConfig = CuratorConfig::default(),
        timezone: String = "".to_owned(),
        slack: SlackConfig = SlackConfig::default(),
        discord: DiscordConfig = DiscordConfig::default(),
        whatsapp: Value = Value::Null,
        telegram: TelegramConfig = TelegramConfig::default(),
        mattermost: MattermostConfig = MattermostConfig::default(),
        matrix: MatrixConfig = MatrixConfig::default(),
        approvals: ApprovalsConfig = ApprovalsConfig::default(),
        command_allowlist: Vec<String> = Vec::new(),
        quick_commands: Value = Value::Null,
        platform_hints: Value = Value::Null,
        plugins: PluginsConfig = PluginsConfig::default(),
        hooks: Value = Value::Null,
        hooks_auto_accept: bool = false,
        personalities: Value = Value::Null,
        auth: AuthConfig = AuthConfig::default(),
        security: SecurityConfig = SecurityConfig::default(),
        cron: CronConfig = CronConfig::default(),
        kanban: KanbanConfig = KanbanConfig::default(),
        bot_mode: BotModeConfig = BotModeConfig::default(),
        code_execution: CodeExecutionConfig = CodeExecutionConfig::default(),
        tools: ToolsConfig = ToolsConfig::default(),
        logging: LoggingConfig = LoggingConfig::default(),
        model_catalog: ModelCatalogConfig = ModelCatalogConfig::default(),
        model_overrides: Value = Value::Null,
        models_dev: ModelsDevConfig = ModelsDevConfig::default(),
        network: NetworkConfig = NetworkConfig::default(),
        monitoring: MonitoringConfig = MonitoringConfig::default(),
        hosted_rooms: HostedRoomsConfig = HostedRoomsConfig::default(),
        gateway: GatewayConfig = GatewayConfig::default(),
        streaming: StreamingConfig = StreamingConfig::default(),
        sessions: SessionsConfig = SessionsConfig::default(),
        onboarding: OnboardingConfig = OnboardingConfig::default(),
        telemetry: TelemetryConfig = TelemetryConfig::default(),
        doctor: DoctorConfig = DoctorConfig::default(),
        updates: UpdatesConfig = UpdatesConfig::default(),
        lsp: LspConfig = LspConfig::default(),
        x_search: XSearchConfig = XSearchConfig::default(),
        vault: VaultConfig = VaultConfig::default(),
        secrets: SecretsConfig = SecretsConfig::default(),
        paste_collapse_threshold: i64 = 5,
        paste_collapse_threshold_fallback: i64 = 5,
        paste_collapse_char_threshold: i64 = 2000,
        bot_desktop: BotDesktopConfig = BotDesktopConfig::default(),
        computer_use: ComputerUseConfig = ComputerUseConfig::default(),
        proxy: ProxyConfig = ProxyConfig::default(),
        desktop: DesktopConfig = DesktopConfig::default(),
        nous: NousConfig = NousConfig::default(),
        vertex: VertexConfig = VertexConfig::default(),
        local_runtime: LocalRuntimeConfig = LocalRuntimeConfig::default(),
        _config_version: i64 = 56,
        platform_toolsets: Value = Value::Null,
        mcp_servers: Value = Value::Null,
        model_aliases: Value = Value::Null,
        platforms: Value = Value::Null,
        provider_routing: Value = Value::Null,
        image_gen: Value = Value::Null,
        timeouts: Value = Value::Null,
        tool_budget: Value = Value::Null,
        group_sessions_per_user: bool = true,
        worktree: bool = true,
        worktree_sync: bool = true,
        container_cpu: i64 = 1,
        container_memory: i64 = 5120,
        container_disk: i64 = 51200,
        container_persistent: bool = true,
    }
}

/// Every leaf key path modelled by [`Config`] (dotted, as in `config_keys.tsv`).
pub const KEYS: &[&str] = &[
    "_config_version",
    "agent.agent_cache.idle_ttl_secs",
    "agent.agent_cache.max_evictions_per_pass",
    "agent.agent_cache.max_size",
    "agent.agent_cache.memory_high_mb",
    "agent.agent_cache.protect_recent",
    "agent.api_max_retries",
    "agent.auto_recovery_cycles",
    "agent.bot_mode_protocol",
    "agent.budget_warning_ratio",
    "agent.build_wait_timeout",
    "agent.clarify_timeout",
    "agent.codex_request_compression",
    "agent.coding_context",
    "agent.coding_instructions",
    "agent.cron_drain_timeout",
    "agent.daybreak",
    "agent.disabled_toolsets",
    "agent.empty_response_guard.cost_threshold_usd",
    "agent.empty_response_guard.enabled",
    "agent.environment_hint",
    "agent.environment_probe",
    "agent.execution_guidance",
    "agent.fast_auto_seconds",
    "agent.gateway_auto_continue_freshness",
    "agent.gateway_notify_interval",
    "agent.gateway_startup_restore_drain_timeout",
    "agent.gateway_startup_warmup_timeout",
    "agent.gateway_timeout",
    "agent.gateway_timeout_warning",
    "agent.gateway_turn_lease_timeout",
    "agent.image_input_mode",
    "agent.intent_ack_continuation",
    "agent.local_stream_stale_timeout",
    "agent.max_turns",
    "agent.max_verify_nudges",
    "agent.parallel_tool_call_guidance",
    "agent.personalities",
    "agent.reasoning_echo",
    "agent.reasoning_effort",
    "agent.reasoning_overrides",
    "agent.reconnect_attention_after",
    "agent.restart_after_turn_timeout",
    "agent.restart_drain_timeout",
    "agent.run_budget_seconds",
    "agent.sanitizer_heal_escalation_threshold",
    "agent.service_tier",
    "agent.session_stall_timeout",
    "agent.stall_guards",
    "agent.stream_drain_timeout",
    "agent.stream_max_lifetime",
    "agent.task_completion_guidance",
    "agent.text_verbosity",
    "agent.tool_use_enforcement",
    "agent.turn_liveness.poll_s",
    "agent.turn_liveness.timeout_s",
    "agent.verify_guidance",
    "agent.verify_on_stop",
    "approvals.approvers",
    "approvals.approvers_only",
    "approvals.cron_mode",
    "approvals.denial_breaker_threshold",
    "approvals.deny",
    "approvals.destructive_slash_confirm",
    "approvals.discord_prompt_timeout",
    "approvals.mcp_reload_confirm",
    "approvals.mode",
    "approvals.single_query_mode",
    "approvals.smart_policy",
    "approvals.timeout",
    "approvals.unattended_mode",
    "attachments.storage",
    "auth.adopt_external_logins",
    "auth.codex_login_flow",
    "auxiliary.approval.api_key",
    "auxiliary.approval.api_version",
    "auxiliary.approval.auth_mode",
    "auxiliary.approval.aws_profile",
    "auxiliary.approval.azure_api_version",
    "auxiliary.approval.base_url",
    "auxiliary.approval.credentials",
    "auxiliary.approval.credentials_file",
    "auxiliary.approval.credentials_path",
    "auxiliary.approval.deployment",
    "auxiliary.approval.deployment_name",
    "auxiliary.approval.entra_scope",
    "auxiliary.approval.extra_body",
    "auxiliary.approval.model",
    "auxiliary.approval.profile",
    "auxiliary.approval.project_id",
    "auxiliary.approval.provider",
    "auxiliary.approval.reasoning_effort",
    "auxiliary.approval.region",
    "auxiliary.approval.timeout",
    "auxiliary.background_review.api_key",
    "auxiliary.background_review.api_version",
    "auxiliary.background_review.auth_mode",
    "auxiliary.background_review.aws_profile",
    "auxiliary.background_review.azure_api_version",
    "auxiliary.background_review.base_url",
    "auxiliary.background_review.credentials",
    "auxiliary.background_review.credentials_file",
    "auxiliary.background_review.credentials_path",
    "auxiliary.background_review.deployment",
    "auxiliary.background_review.deployment_name",
    "auxiliary.background_review.enabled",
    "auxiliary.background_review.entra_scope",
    "auxiliary.background_review.extra_body",
    "auxiliary.background_review.model",
    "auxiliary.background_review.profile",
    "auxiliary.background_review.project_id",
    "auxiliary.background_review.provider",
    "auxiliary.background_review.reasoning_effort",
    "auxiliary.background_review.region",
    "auxiliary.background_review.timeout",
    "auxiliary.compression.api_key",
    "auxiliary.compression.api_version",
    "auxiliary.compression.auth_mode",
    "auxiliary.compression.aws_profile",
    "auxiliary.compression.azure_api_version",
    "auxiliary.compression.base_url",
    "auxiliary.compression.credentials",
    "auxiliary.compression.credentials_file",
    "auxiliary.compression.credentials_path",
    "auxiliary.compression.deployment",
    "auxiliary.compression.deployment_name",
    "auxiliary.compression.entra_scope",
    "auxiliary.compression.extra_body",
    "auxiliary.compression.model",
    "auxiliary.compression.no_progress_timeout",
    "auxiliary.compression.profile",
    "auxiliary.compression.project_id",
    "auxiliary.compression.provider",
    "auxiliary.compression.reasoning_effort",
    "auxiliary.compression.region",
    "auxiliary.compression.timeout",
    "auxiliary.curator.api_key",
    "auxiliary.curator.api_version",
    "auxiliary.curator.auth_mode",
    "auxiliary.curator.aws_profile",
    "auxiliary.curator.azure_api_version",
    "auxiliary.curator.base_url",
    "auxiliary.curator.credentials",
    "auxiliary.curator.credentials_file",
    "auxiliary.curator.credentials_path",
    "auxiliary.curator.deployment",
    "auxiliary.curator.deployment_name",
    "auxiliary.curator.entra_scope",
    "auxiliary.curator.extra_body",
    "auxiliary.curator.model",
    "auxiliary.curator.profile",
    "auxiliary.curator.project_id",
    "auxiliary.curator.provider",
    "auxiliary.curator.reasoning_effort",
    "auxiliary.curator.region",
    "auxiliary.curator.timeout",
    "auxiliary.free_only",
    "auxiliary.goal_judge.api_key",
    "auxiliary.goal_judge.api_version",
    "auxiliary.goal_judge.auth_mode",
    "auxiliary.goal_judge.aws_profile",
    "auxiliary.goal_judge.azure_api_version",
    "auxiliary.goal_judge.base_url",
    "auxiliary.goal_judge.credentials",
    "auxiliary.goal_judge.credentials_file",
    "auxiliary.goal_judge.credentials_path",
    "auxiliary.goal_judge.deployment",
    "auxiliary.goal_judge.deployment_name",
    "auxiliary.goal_judge.entra_scope",
    "auxiliary.goal_judge.extra_body",
    "auxiliary.goal_judge.model",
    "auxiliary.goal_judge.profile",
    "auxiliary.goal_judge.project_id",
    "auxiliary.goal_judge.provider",
    "auxiliary.goal_judge.reasoning_effort",
    "auxiliary.goal_judge.region",
    "auxiliary.goal_judge.timeout",
    "auxiliary.group_router.api_key",
    "auxiliary.group_router.api_version",
    "auxiliary.group_router.auth_mode",
    "auxiliary.group_router.aws_profile",
    "auxiliary.group_router.azure_api_version",
    "auxiliary.group_router.base_url",
    "auxiliary.group_router.credentials",
    "auxiliary.group_router.credentials_file",
    "auxiliary.group_router.credentials_path",
    "auxiliary.group_router.deployment",
    "auxiliary.group_router.deployment_name",
    "auxiliary.group_router.entra_scope",
    "auxiliary.group_router.extra_body",
    "auxiliary.group_router.model",
    "auxiliary.group_router.profile",
    "auxiliary.group_router.project_id",
    "auxiliary.group_router.provider",
    "auxiliary.group_router.reasoning_effort",
    "auxiliary.group_router.region",
    "auxiliary.group_router.timeout",
    "auxiliary.kanban_decomposer.api_key",
    "auxiliary.kanban_decomposer.api_version",
    "auxiliary.kanban_decomposer.auth_mode",
    "auxiliary.kanban_decomposer.aws_profile",
    "auxiliary.kanban_decomposer.azure_api_version",
    "auxiliary.kanban_decomposer.base_url",
    "auxiliary.kanban_decomposer.credentials",
    "auxiliary.kanban_decomposer.credentials_file",
    "auxiliary.kanban_decomposer.credentials_path",
    "auxiliary.kanban_decomposer.deployment",
    "auxiliary.kanban_decomposer.deployment_name",
    "auxiliary.kanban_decomposer.entra_scope",
    "auxiliary.kanban_decomposer.extra_body",
    "auxiliary.kanban_decomposer.model",
    "auxiliary.kanban_decomposer.profile",
    "auxiliary.kanban_decomposer.project_id",
    "auxiliary.kanban_decomposer.provider",
    "auxiliary.kanban_decomposer.reasoning_effort",
    "auxiliary.kanban_decomposer.region",
    "auxiliary.kanban_decomposer.timeout",
    "auxiliary.mcp.api_key",
    "auxiliary.mcp.api_version",
    "auxiliary.mcp.auth_mode",
    "auxiliary.mcp.aws_profile",
    "auxiliary.mcp.azure_api_version",
    "auxiliary.mcp.base_url",
    "auxiliary.mcp.credentials",
    "auxiliary.mcp.credentials_file",
    "auxiliary.mcp.credentials_path",
    "auxiliary.mcp.deployment",
    "auxiliary.mcp.deployment_name",
    "auxiliary.mcp.entra_scope",
    "auxiliary.mcp.extra_body",
    "auxiliary.mcp.model",
    "auxiliary.mcp.profile",
    "auxiliary.mcp.project_id",
    "auxiliary.mcp.provider",
    "auxiliary.mcp.reasoning_effort",
    "auxiliary.mcp.region",
    "auxiliary.mcp.timeout",
    "auxiliary.memory_query_rewrite.api_key",
    "auxiliary.memory_query_rewrite.api_version",
    "auxiliary.memory_query_rewrite.auth_mode",
    "auxiliary.memory_query_rewrite.aws_profile",
    "auxiliary.memory_query_rewrite.azure_api_version",
    "auxiliary.memory_query_rewrite.base_url",
    "auxiliary.memory_query_rewrite.credentials",
    "auxiliary.memory_query_rewrite.credentials_file",
    "auxiliary.memory_query_rewrite.credentials_path",
    "auxiliary.memory_query_rewrite.deployment",
    "auxiliary.memory_query_rewrite.deployment_name",
    "auxiliary.memory_query_rewrite.entra_scope",
    "auxiliary.memory_query_rewrite.extra_body",
    "auxiliary.memory_query_rewrite.model",
    "auxiliary.memory_query_rewrite.profile",
    "auxiliary.memory_query_rewrite.project_id",
    "auxiliary.memory_query_rewrite.provider",
    "auxiliary.memory_query_rewrite.region",
    "auxiliary.memory_query_rewrite.timeout",
    "auxiliary.moa_aggregator.api_key",
    "auxiliary.moa_aggregator.api_version",
    "auxiliary.moa_aggregator.auth_mode",
    "auxiliary.moa_aggregator.aws_profile",
    "auxiliary.moa_aggregator.azure_api_version",
    "auxiliary.moa_aggregator.base_url",
    "auxiliary.moa_aggregator.credentials",
    "auxiliary.moa_aggregator.credentials_file",
    "auxiliary.moa_aggregator.credentials_path",
    "auxiliary.moa_aggregator.deployment",
    "auxiliary.moa_aggregator.deployment_name",
    "auxiliary.moa_aggregator.entra_scope",
    "auxiliary.moa_aggregator.extra_body",
    "auxiliary.moa_aggregator.model",
    "auxiliary.moa_aggregator.profile",
    "auxiliary.moa_aggregator.project_id",
    "auxiliary.moa_aggregator.provider",
    "auxiliary.moa_aggregator.region",
    "auxiliary.moa_aggregator.timeout",
    "auxiliary.moa_reference.api_key",
    "auxiliary.moa_reference.api_version",
    "auxiliary.moa_reference.auth_mode",
    "auxiliary.moa_reference.aws_profile",
    "auxiliary.moa_reference.azure_api_version",
    "auxiliary.moa_reference.base_url",
    "auxiliary.moa_reference.credentials",
    "auxiliary.moa_reference.credentials_file",
    "auxiliary.moa_reference.credentials_path",
    "auxiliary.moa_reference.deployment",
    "auxiliary.moa_reference.deployment_name",
    "auxiliary.moa_reference.entra_scope",
    "auxiliary.moa_reference.extra_body",
    "auxiliary.moa_reference.model",
    "auxiliary.moa_reference.profile",
    "auxiliary.moa_reference.project_id",
    "auxiliary.moa_reference.provider",
    "auxiliary.moa_reference.region",
    "auxiliary.moa_reference.timeout",
    "auxiliary.monitor.api_key",
    "auxiliary.monitor.api_version",
    "auxiliary.monitor.auth_mode",
    "auxiliary.monitor.aws_profile",
    "auxiliary.monitor.azure_api_version",
    "auxiliary.monitor.base_url",
    "auxiliary.monitor.credentials",
    "auxiliary.monitor.credentials_file",
    "auxiliary.monitor.credentials_path",
    "auxiliary.monitor.deployment",
    "auxiliary.monitor.deployment_name",
    "auxiliary.monitor.entra_scope",
    "auxiliary.monitor.extra_body",
    "auxiliary.monitor.model",
    "auxiliary.monitor.profile",
    "auxiliary.monitor.project_id",
    "auxiliary.monitor.provider",
    "auxiliary.monitor.reasoning_effort",
    "auxiliary.monitor.region",
    "auxiliary.monitor.timeout",
    "auxiliary.openrouter_model",
    "auxiliary.profile_describer.api_key",
    "auxiliary.profile_describer.api_version",
    "auxiliary.profile_describer.auth_mode",
    "auxiliary.profile_describer.aws_profile",
    "auxiliary.profile_describer.azure_api_version",
    "auxiliary.profile_describer.base_url",
    "auxiliary.profile_describer.credentials",
    "auxiliary.profile_describer.credentials_file",
    "auxiliary.profile_describer.credentials_path",
    "auxiliary.profile_describer.deployment",
    "auxiliary.profile_describer.deployment_name",
    "auxiliary.profile_describer.entra_scope",
    "auxiliary.profile_describer.extra_body",
    "auxiliary.profile_describer.model",
    "auxiliary.profile_describer.profile",
    "auxiliary.profile_describer.project_id",
    "auxiliary.profile_describer.provider",
    "auxiliary.profile_describer.reasoning_effort",
    "auxiliary.profile_describer.region",
    "auxiliary.profile_describer.timeout",
    "auxiliary.review.api_key",
    "auxiliary.review.api_mode",
    "auxiliary.review.api_version",
    "auxiliary.review.auth_mode",
    "auxiliary.review.aws_profile",
    "auxiliary.review.azure_api_version",
    "auxiliary.review.base_url",
    "auxiliary.review.credentials",
    "auxiliary.review.credentials_file",
    "auxiliary.review.credentials_path",
    "auxiliary.review.deployment",
    "auxiliary.review.deployment_name",
    "auxiliary.review.entra_scope",
    "auxiliary.review.model",
    "auxiliary.review.profile",
    "auxiliary.review.project_id",
    "auxiliary.review.provider",
    "auxiliary.review.region",
    "auxiliary.stream_only_base_urls",
    "auxiliary.title_generation.api_key",
    "auxiliary.title_generation.api_version",
    "auxiliary.title_generation.auth_mode",
    "auxiliary.title_generation.aws_profile",
    "auxiliary.title_generation.azure_api_version",
    "auxiliary.title_generation.base_url",
    "auxiliary.title_generation.credentials",
    "auxiliary.title_generation.credentials_file",
    "auxiliary.title_generation.credentials_path",
    "auxiliary.title_generation.deployment",
    "auxiliary.title_generation.deployment_name",
    "auxiliary.title_generation.enabled",
    "auxiliary.title_generation.entra_scope",
    "auxiliary.title_generation.extra_body",
    "auxiliary.title_generation.language",
    "auxiliary.title_generation.model",
    "auxiliary.title_generation.model_upgrade_enabled",
    "auxiliary.title_generation.prefer_fast_model",
    "auxiliary.title_generation.profile",
    "auxiliary.title_generation.project_id",
    "auxiliary.title_generation.provider",
    "auxiliary.title_generation.reasoning_effort",
    "auxiliary.title_generation.region",
    "auxiliary.title_generation.timeout",
    "auxiliary.transient_retries",
    "auxiliary.triage_specifier.api_key",
    "auxiliary.triage_specifier.api_version",
    "auxiliary.triage_specifier.auth_mode",
    "auxiliary.triage_specifier.aws_profile",
    "auxiliary.triage_specifier.azure_api_version",
    "auxiliary.triage_specifier.base_url",
    "auxiliary.triage_specifier.credentials",
    "auxiliary.triage_specifier.credentials_file",
    "auxiliary.triage_specifier.credentials_path",
    "auxiliary.triage_specifier.deployment",
    "auxiliary.triage_specifier.deployment_name",
    "auxiliary.triage_specifier.entra_scope",
    "auxiliary.triage_specifier.extra_body",
    "auxiliary.triage_specifier.model",
    "auxiliary.triage_specifier.profile",
    "auxiliary.triage_specifier.project_id",
    "auxiliary.triage_specifier.provider",
    "auxiliary.triage_specifier.reasoning_effort",
    "auxiliary.triage_specifier.region",
    "auxiliary.triage_specifier.timeout",
    "auxiliary.tts_audio_tags.api_key",
    "auxiliary.tts_audio_tags.api_version",
    "auxiliary.tts_audio_tags.auth_mode",
    "auxiliary.tts_audio_tags.aws_profile",
    "auxiliary.tts_audio_tags.azure_api_version",
    "auxiliary.tts_audio_tags.base_url",
    "auxiliary.tts_audio_tags.credentials",
    "auxiliary.tts_audio_tags.credentials_file",
    "auxiliary.tts_audio_tags.credentials_path",
    "auxiliary.tts_audio_tags.deployment",
    "auxiliary.tts_audio_tags.deployment_name",
    "auxiliary.tts_audio_tags.entra_scope",
    "auxiliary.tts_audio_tags.extra_body",
    "auxiliary.tts_audio_tags.model",
    "auxiliary.tts_audio_tags.profile",
    "auxiliary.tts_audio_tags.project_id",
    "auxiliary.tts_audio_tags.provider",
    "auxiliary.tts_audio_tags.reasoning_effort",
    "auxiliary.tts_audio_tags.region",
    "auxiliary.tts_audio_tags.timeout",
    "auxiliary.vision.api_key",
    "auxiliary.vision.api_version",
    "auxiliary.vision.auth_mode",
    "auxiliary.vision.aws_profile",
    "auxiliary.vision.azure_api_version",
    "auxiliary.vision.base_url",
    "auxiliary.vision.credentials",
    "auxiliary.vision.credentials_file",
    "auxiliary.vision.credentials_path",
    "auxiliary.vision.deployment",
    "auxiliary.vision.deployment_name",
    "auxiliary.vision.download_timeout",
    "auxiliary.vision.entra_scope",
    "auxiliary.vision.extra_body",
    "auxiliary.vision.model",
    "auxiliary.vision.profile",
    "auxiliary.vision.project_id",
    "auxiliary.vision.provider",
    "auxiliary.vision.reasoning_effort",
    "auxiliary.vision.region",
    "auxiliary.vision.timeout",
    "auxiliary.voice_chat.api_key",
    "auxiliary.voice_chat.api_version",
    "auxiliary.voice_chat.auth_mode",
    "auxiliary.voice_chat.aws_profile",
    "auxiliary.voice_chat.azure_api_version",
    "auxiliary.voice_chat.base_url",
    "auxiliary.voice_chat.credentials",
    "auxiliary.voice_chat.credentials_file",
    "auxiliary.voice_chat.credentials_path",
    "auxiliary.voice_chat.deployment",
    "auxiliary.voice_chat.deployment_name",
    "auxiliary.voice_chat.entra_scope",
    "auxiliary.voice_chat.extra_body",
    "auxiliary.voice_chat.model",
    "auxiliary.voice_chat.profile",
    "auxiliary.voice_chat.project_id",
    "auxiliary.voice_chat.provider",
    "auxiliary.voice_chat.reasoning_effort",
    "auxiliary.voice_chat.region",
    "auxiliary.voice_chat.timeout",
    "bedrock.discovery.enabled",
    "bedrock.discovery.provider_filter",
    "bedrock.discovery.refresh_interval",
    "bedrock.guardrail.guardrail_identifier",
    "bedrock.guardrail.guardrail_version",
    "bedrock.guardrail.stream_processing_mode",
    "bedrock.guardrail.trace",
    "bedrock.region",
    "bot_desktop.auto_start",
    "bot_desktop.geometry",
    "bot_desktop.idle_stop_minutes",
    "bot_desktop.min_free_memory_mb",
    "bot_desktop.placement",
    "bot_mode.envelope_ttl_seconds",
    "bot_mode.turn_wait_seconds",
    "browser.allow_private_urls",
    "browser.auto_local_for_private_urls",
    "browser.camofox",
    "browser.cdp_url",
    "browser.cloud_provider",
    "browser.chromium_args",
    "browser.command_timeout",
    "browser.dialog_policy",
    "browser.dialog_timeout_s",
    "browser.engine",
    "browser.executable_path",
    "browser.headed",
    "browser.inactivity_timeout",
    "browser.real_profile_autoclose",
    "browser.real_profile_pin",
    "browser.use_real_profile",
    "browser.user_data_dir",
    "checkpoints.auto_prune",
    "checkpoints.enabled",
    "checkpoints.max_file_size_mb",
    "checkpoints.max_snapshots",
    "checkpoints.max_total_size_mb",
    "checkpoints.min_interval_hours",
    "checkpoints.retention_days",
    "code_execution.kernel_idle_timeout",
    "code_execution.max_session_kernels",
    "code_execution.max_tool_calls",
    "code_execution.mode",
    "code_execution.timeout",
    "command_allowlist",
    "compression.abort_on_summary_failure",
    "compression.checkpoint_required",
    "compression.codex_app_server_auto",
    "compression.codex_gpt55_autoraise",
    "compression.codex_gpt55_autoraise_notice",
    "compression.codex_responses_compact_threshold",
    "compression.codex_responses_native",
    "compression.context_timeout_seconds",
    "compression.context_total_ceiling_seconds",
    "compression.enabled",
    "compression.hygiene_failure_cooldown_seconds",
    "compression.hygiene_hard_message_limit",
    "compression.hygiene_max_turn_hold_seconds",
    "compression.hygiene_timeout_seconds",
    "compression.hygiene_total_ceiling_seconds",
    "compression.idle_compact_after_seconds",
    "compression.in_place",
    "compression.max_attempts",
    "compression.micro_compact",
    "compression.micro_compact_defrag_threshold_tokens",
    "compression.micro_compact_every_n_turns",
    "compression.min_tail_user_messages",
    "compression.model_thresholds",
    "compression.prepare_ahead",
    "compression.proactive_prune_min_reclaim_tokens",
    "compression.proactive_prune_min_result_chars",
    "compression.proactive_prune_tokens",
    "compression.progress_notices",
    "compression.protect_first_n",
    "compression.protect_last_n",
    "compression.tail_mode",
    "compression.target_ratio",
    "compression.threshold",
    "compression.threshold_tokens",
    "computer_use.allow_unsigned_driver",
    "computer_use.autostart",
    "computer_use.ax_max_elements",
    "computer_use.capability_manifest",
    "computer_use.capture_after_mode",
    "computer_use.cua_telemetry",
    "computer_use.max_image_dimension",
    "computer_use.native_wayland",
    "computer_use.no_overlay",
    "computer_use.permission_mode",
    "container_cpu",
    "container_disk",
    "container_memory",
    "container_persistent",
    "context.engine",
    "context.memory_trim.cooldown_seconds",
    "context.memory_trim.enabled",
    "context.memory_trim.info_log_min_delta_mb",
    "context.memory_trim.log_every_n",
    "context_file_max_chars",
    "context_file_read_timeout",
    "credential_pool_strategies",
    "cron.allow_agent_scheduling",
    "cron.catch_up_missed",
    "cron.chronos.callback_url",
    "cron.chronos.expected_audience",
    "cron.chronos.nas_jwks_url",
    "cron.chronos.portal_url",
    "cron.delivery.notify",
    "cron.failure_repeat_alert_hours",
    "cron.max_parallel_jobs",
    "cron.media_send_timeout_seconds",
    "cron.mirror_delivery",
    "cron.model",
    "cron.model_provider",
    "cron.output_retention",
    "cron.preflight",
    "cron.provider",
    "cron.require_restart_safe_scope",
    "cron.script_timeout_seconds",
    "cron.session_db_timeout_seconds",
    "cron.wrap_response",
    "curator.archive_after_days",
    "curator.archive_ttl_days",
    "curator.backup.enabled",
    "curator.backup.keep",
    "curator.consolidate",
    "curator.enabled",
    "curator.interval_hours",
    "curator.min_idle_hours",
    "curator.prune_builtins",
    "curator.stale_after_days",
    "dashboard.basic_auth.password",
    "dashboard.basic_auth.password_hash",
    "dashboard.basic_auth.secret",
    "dashboard.basic_auth.session_ttl_seconds",
    "dashboard.basic_auth.username",
    "dashboard.compute_host_heartbeat_secs",
    "dashboard.compute_host_respawn_max",
    "dashboard.drain_auth.min_secret_chars",
    "dashboard.drain_auth.scope",
    "dashboard.oauth.client_id",
    "dashboard.oauth.portal_url",
    "dashboard.public_url",
    "dashboard.session_token_auth.enabled",
    "dashboard.show_token_analytics",
    "dashboard.startup_orphan_sweep",
    "dashboard.theme",
    "dashboard.trusted_proxies",
    "dashboard.turn_isolation",
    "dashboard.ws_orphan_activity_stale_s",
    "dashboard.ws_orphan_reap_grace_s",
    "dashboard.ws_ping_interval",
    "dashboard.ws_ping_timeout",
    "database.journal_mode",
    "database.journal_size_limit",
    "database.synchronous",
    "database.wal_autocheckpoint",
    "delegation.api_key",
    "delegation.api_mode",
    "delegation.auto_resume",
    "delegation.auto_resume_deadline_minutes",
    "delegation.backend",
    "delegation.backends",
    "delegation.base_url",
    "delegation.child_timeout_seconds",
    "delegation.compression_threshold_tokens",
    "delegation.fallback_providers",
    "delegation.gateway_mode",
    "delegation.independent_completions",
    "delegation.inherit_mcp_toolsets",
    "delegation.max_concurrent_children",
    "delegation.max_iterations",
    "delegation.max_resumable",
    "delegation.max_spawn_depth",
    "delegation.max_summary_chars",
    "delegation.model",
    "delegation.oneshot_max_children",
    "delegation.orchestrator_enabled",
    "delegation.prefix_stagger_seconds",
    "delegation.provider",
    "delegation.reasoning_effort",
    "delegation.request_overrides",
    "delegation.resumable_ttl_hours",
    "delegation.subagent_auto_approve",
    "delegation.surface_child_process_notifications",
    "delegation.worktree_isolation",
    "desktop.auto_continue.enabled",
    "desktop.auto_continue.freshness_minutes",
    "desktop.auto_continue.max_attempts",
    "desktop.disable_gpu",
    "desktop.electron_flags",
    "desktop.font_family",
    "desktop.macos_signing_identity",
    "desktop.manage_launcher_entry",
    "desktop.ozone_platform_hint",
    "desktop.password_store",
    "desktop.renderer_accessibility",
    "desktop.renderer_max_old_space_mb",
    "desktop.repo_scan_enabled",
    "desktop.repo_scan_exclude_paths",
    "desktop.repo_scan_roots",
    "desktop.ssh_path",
    "discord.allow_any_attachment",
    "discord.allowed_channels",
    "discord.approval_mentions",
    "discord.auto_thread",
    "discord.bots_require_inline_mention",
    "discord.channel_prompts",
    "discord.dm_role_auth_guild",
    "discord.free_response_auto_thread",
    "discord.free_response_channels",
    "discord.history_backfill",
    "discord.history_backfill_limit",
    "discord.max_attachment_bytes",
    "discord.missed_message_backfill.channels",
    "discord.missed_message_backfill.enabled",
    "discord.missed_message_backfill.limit",
    "discord.missed_message_backfill.max_attempts",
    "discord.missed_message_backfill.max_dispatches",
    "discord.missed_message_backfill.window_seconds",
    "discord.reactions",
    "discord.require_mention",
    "discord.server_actions",
    "discord.thread_require_mention",
    "discord.voice_channel_inactivity_timeout_seconds",
    "discord.voice_fx.ack_enabled",
    "discord.voice_fx.ack_phrases",
    "discord.voice_fx.ambient_enabled",
    "discord.voice_fx.ambient_gain",
    "discord.voice_fx.ambient_path",
    "discord.voice_fx.duck_gain",
    "discord.voice_fx.enabled",
    "discord.voice_fx.speech_gain",
    "discord.voice_playback_timeout_seconds",
    "discord.websocket_event_max_silence_seconds",
    "discord.websocket_heartbeat_ack_max_age_seconds",
    "discord.websocket_liveness_failure_threshold",
    "discord.websocket_liveness_interval_seconds",
    "discord.websocket_max_latency_seconds",
    "display.background_process_notifications",
    "display.battery",
    "display.bell_on_complete",
    "display.bell_on_prompt",
    "display.busy_ack_detail",
    "display.busy_input_mode",
    "display.busy_steer_ack_enabled",
    "display.cleanup_progress",
    "display.cli_layout",
    "display.cli_multiline_shortcuts",
    "display.cli_rebuild_scrollback_on_redraw",
    "display.cli_refresh_interval",
    "display.compact",
    "display.credits_notices",
    "display.ephemeral_system_ttl",
    "display.file_mutation_verifier",
    "display.final_response_markdown",
    "display.focus_saved_tool_progress",
    "display.focus_view",
    "display.friendly_tool_labels",
    "display.inline_diffs",
    "display.inline_images",
    "display.interface",
    "display.interim_assistant_messages",
    "display.language",
    "display.long_running_notifications",
    "display.memory_notifications",
    "display.persist_prompts",
    "display.persistent_output",
    "display.persistent_output_max_lines",
    "display.personality",
    "display.pet.enabled",
    "display.pet.render_mode",
    "display.pet.scale",
    "display.pet.slug",
    "display.pet.unicode_cols",
    "display.platforms.discord.streaming",
    "display.platforms.slack.streaming",
    "display.platforms.telegram.streaming",
    "display.program_resume",
    "display.program_status",
    "display.reasoning_full",
    "display.reasoning_style",
    "display.resume_display",
    "display.resume_exchanges",
    "display.resume_last_session",
    "display.resume_max_assistant_chars",
    "display.resume_max_assistant_lines",
    "display.resume_max_user_chars",
    "display.resume_skip_tool_only",
    "display.runtime_footer.enabled",
    "display.runtime_footer.fields",
    "display.show_commentary",
    "display.show_cost",
    "display.show_reasoning",
    "display.skin",
    "display.spinner_token_flow",
    "display.status_bar.fields",
    "display.status_phrases",
    "display.streaming",
    "display.suppress_warning_notifications",
    "display.timestamp_format",
    "display.timestamps",
    "display.tool_preview_length",
    "display.tool_progress",
    "display.tool_progress_command",
    "display.tool_progress_grouping",
    "display.tui_agents_nudge",
    "display.tui_auto_resume_recent",
    "display.tui_native",
    "display.tui_status_indicator",
    "display.turn_completion_explainer",
    "display.turn_summary",
    "display.user_message_preview.first_lines",
    "display.user_message_preview.last_lines",
    "display.vim_mode",
    "doctor.live_probe_timeout",
    "fallback.min_switch_reset_seconds",
    "fallback_providers",
    "file_read_max_chars",
    "gateway.allow_all_users",
    "gateway.api_server.history_tool_output_max_chars",
    "gateway.api_server.max_concurrent_runs",
    "gateway.auto_multiplex_migration",
    "gateway.bot_loop_guard.bot_replies_expect_reply",
    "gateway.bot_loop_guard.cooldown_seconds",
    "gateway.bot_loop_guard.enabled",
    "gateway.bot_loop_guard.max_events",
    "gateway.bot_loop_guard.max_hops",
    "gateway.bot_loop_guard.window_seconds",
    "gateway.delivery_ledger",
    "gateway.loop_watchdog",
    "gateway.loop_watchdog_max_strikes",
    "gateway.loop_watchdog_probe_interval_s",
    "gateway.loop_watchdog_probe_timeout_s",
    "gateway.max_inbound_media_bytes",
    "gateway.media_delivery_allow_dirs",
    "gateway.message_timestamps.enabled",
    "gateway.multiplex_profiles",
    "gateway.platform_connect_timeout",
    "gateway.profile_routes",
    "gateway.respawn_storm.max_starts",
    "gateway.respawn_storm.window_seconds",
    "gateway.restart_loop_guard.max_gap_seconds",
    "gateway.restart_loop_guard.max_restarts",
    "gateway.restart_loop_guard.window_seconds",
    "gateway.scale_to_zero.idle_timeout_minutes",
    "gateway.service_install_choice",
    "gateway.sessiondb_loop_guard",
    "gateway.signal_interrupt_grace_timeout",
    "gateway.startup_watchdog",
    "gateway.startup_watchdog_timeout_seconds",
    "gateway.strict",
    "gateway.trust_env",
    "gateway.trust_recent_files",
    "gateway.trust_recent_files_seconds",
    "gateway.unmanaged_idle_exit_seconds",
    "gateway.write_sessions_json",
    "goals.max_turns",
    "group_sessions_per_user",
    "hooks",
    "hooks_auto_accept",
    "hosted_rooms.discussion.max_messages",
    "hosted_rooms.discussion.max_rounds",
    "human_delay.max_ms",
    "human_delay.min_ms",
    "human_delay.mode",
    "image_gen",
    "kanban.auto_decompose",
    "kanban.auto_decompose_per_tick",
    "kanban.auto_subscribe_on_create",
    "kanban.default_assignee",
    "kanban.dispatch_in_gateway",
    "kanban.dispatch_interval_seconds",
    "kanban.dispatch_profiles",
    "kanban.dispatch_stale_timeout_seconds",
    "kanban.done_sub_retention_days",
    "kanban.failure_limit",
    "kanban.max_in_progress",
    "kanban.max_in_progress_per_profile",
    "kanban.notify_in_gateway",
    "kanban.orchestrator_profile",
    "kanban.reconcile_orphans",
    "kanban.review_dispatch",
    "kanban.worker_log_backup_count",
    "kanban.worker_log_rotate_bytes",
    "local_runtime.backend",
    "local_runtime.detect_ports",
    "local_runtime.enabled",
    "local_runtime.models_max",
    "local_runtime.port",
    "logging.backup_count",
    "logging.level",
    "logging.max_size_mb",
    "loops.max_ticks",
    "loops.min_interval_seconds",
    "loops.self_paced_ceiling_seconds",
    "loops.self_paced_floor_seconds",
    "lsp.broken_retry_seconds",
    "lsp.enabled",
    "lsp.exclude_roots",
    "lsp.idle_timeout",
    "lsp.install_strategy",
    "lsp.package_manager",
    "lsp.servers",
    "lsp.trusted_workspaces",
    "lsp.wait_mode",
    "lsp.wait_timeout",
    "lsp.warmup_timeout",
    "matrix.allowed_rooms",
    "matrix.free_response_rooms",
    "matrix.require_mention",
    "mattermost.allowed_channels",
    "mattermost.channel_prompts",
    "mattermost.free_response_channels",
    "mattermost.require_mention",
    "max_concurrent_sessions",
    "max_live_sessions",
    "mcp.auto_reload_on_config_change",
    "mcp.discovery_concurrency",
    "mcp_discovery_timeout",
    "mcp_servers",
    "mcp_single_query_discovery_timeout",
    "memory.memory_char_limit",
    "memory.memory_enabled",
    "memory.nudge_interval",
    "memory.prefetch_spill_enabled",
    "memory.provider",
    "memory.user_char_limit",
    "memory.user_profile_enabled",
    "memory.write_approval",
    "moa.active_preset",
    "moa.default_preset",
    "moa.presets",
    "moa.privacy_filter",
    "moa.save_traces",
    "moa.trace_dir",
    "model",
    "model.api_key",
    "model.api_key_env",
    "model.api_version",
    "model.auth_mode",
    "model.aws_profile",
    "model.azure_api_version",
    "model.base_url",
    "model.context_length",
    "model.credentials",
    "model.credentials_file",
    "model.credentials_path",
    "model.default",
    "model.default_headers",
    "model.deployment",
    "model.deployment_name",
    "model.entra",
    "model.entra_scope",
    "model.extra_headers",
    "model.key_env",
    "model.max_tokens",
    "model.ollama_num_ctx",
    "model.persist_switch_by_default",
    "model.profile",
    "model.project_id",
    "model.provider",
    "model.providers",
    "model.region",
    "model.session_affinity_header",
    "model.streaming",
    "model_aliases",
    "model_catalog.enabled",
    "model_catalog.providers",
    "model_catalog.ttl_minutes",
    "model_catalog.url",
    "model_overrides",
    "models_dev.url",
    "monitoring.export.otlp.enabled",
    "monitoring.export.otlp.endpoint",
    "monitoring.export.otlp.headers_env",
    "monitoring.gateway_health_export.diagnostic_events_enabled",
    "monitoring.gateway_health_export.enabled",
    "monitoring.gateway_health_export.export_interval_seconds",
    "monitoring.gateway_health_export.logs_export_interval_seconds",
    "monitoring.gateway_health_export.metrics_enabled",
    "monitoring.gateway_health_export.resource_attributes",
    "monitoring.gateway_health_export.warning_error_events_enabled",
    "monitoring.install_id",
    "network.force_ipv4",
    "nous.anthropic_wire",
    "nous.guest",
    "nous.keepalive_interval_seconds",
    "onboarding.profile_build",
    "onboarding.run",
    "onboarding.seen",
    "onboarding.step",
    "openrouter.min_coding_score",
    "openrouter.response_cache",
    "openrouter.response_cache_ttl",
    "paste_collapse_char_threshold",
    "paste_collapse_threshold",
    "paste_collapse_threshold_fallback",
    "personalities",
    "platform_hints",
    "platform_toolsets",
    "platforms",
    "plugins.auto_apply",
    "plugins.auto_update_check_hours",
    "plugins.clone_timeout_seconds",
    "plugins.hook_callback_timeout",
    "plugins.host.launcher",
    "plugins.isolation",
    "plugins.load_timeout_seconds",
    "plugins.scan_on_install",
    "prefill_messages_file",
    "privacy.redact_pii",
    "prompt_caching.cache_ttl",
    "prompt_caching.route_ttl_ceilings",
    "provider_routing",
    "providers",
    "proxy.allow_env_fallback",
    "proxy.auto_install",
    "proxy.credential_source",
    "proxy.enabled",
    "proxy.enforce_on_docker",
    "proxy.extra_allowed_hosts",
    "proxy.tunnel_port",
    "proxy.upstream_deny_cidrs",
    "quick_commands",
    "runtime.malloc_arena_max",
    "runtime.nofile_soft_limit",
    "secrets.bitwarden.access_token_env",
    "secrets.bitwarden.auto_install",
    "secrets.bitwarden.binary_path",
    "secrets.bitwarden.cache_ttl_seconds",
    "secrets.bitwarden.enabled",
    "secrets.bitwarden.encrypted_cache.enabled",
    "secrets.bitwarden.encrypted_cache.max_stale_seconds",
    "secrets.bitwarden.override_existing",
    "secrets.bitwarden.project_id",
    "secrets.bitwarden.server_url",
    "secrets.onepassword.account",
    "secrets.onepassword.binary_path",
    "secrets.onepassword.cache_ttl_seconds",
    "secrets.onepassword.enabled",
    "secrets.onepassword.env",
    "secrets.onepassword.override_existing",
    "secrets.onepassword.service_account_token_env",
    "security.acked_advisories",
    "security.allow_data_training_tiers_noninteractive",
    "security.allow_lazy_installs",
    "security.allow_private_urls",
    "security.approval.transport",
    "security.approval.transport_fallback",
    "security.fake_ip_ranges",
    "security.protected_instruction_extra_patterns",
    "security.protected_instruction_files",
    "security.redact_phone_numbers",
    "security.redact_secrets",
    "security.website_blocklist.domains",
    "security.website_blocklist.enabled",
    "security.website_blocklist.shared_files",
    "session.terminal_continue",
    "sessions.auto_archive",
    "sessions.auto_archive_days",
    "sessions.auto_prune",
    "sessions.fts_optimize_notice",
    "sessions.max_export_messages",
    "sessions.max_resume_messages",
    "sessions.min_interval_hours",
    "sessions.min_vacuum_interval_days",
    "sessions.orphan_end_grace_s",
    "sessions.retention_days",
    "sessions.search_slow_ms",
    "sessions.show_subagents",
    "sessions.vacuum_after_prune",
    "skills.auto_load",
    "skills.create_dir",
    "skills.creation_nudge_interval",
    "skills.external_dirs",
    "skills.guard_agent_created",
    "skills.index_desc_limit",
    "skills.inline_shell",
    "skills.inline_shell_timeout",
    "skills.ledger",
    "skills.ledger_max_bytes",
    "skills.project_discovery",
    "skills.template_vars",
    "skills.tier1_advisory",
    "skills.trusted_project_dirs",
    "skills.write_approval",
    "slack.allowed_channels",
    "slack.channel_prompts",
    "slack.free_response_channels",
    "slack.ignore_other_user_mentions",
    "slack.require_mention",
    "slack.require_mention_channels",
    "slack.thread_require_mention",
    "streaming.buffer_threshold",
    "streaming.cursor",
    "streaming.edit_interval",
    "streaming.enabled",
    "streaming.fresh_final_after_seconds",
    "streaming.transport",
    "stt.cloud_trim_keep_ms",
    "stt.cloud_trim_silence",
    "stt.cloud_trim_threshold_db",
    "stt.deepinfra.model",
    "stt.echo_transcripts",
    "stt.elevenlabs.diarize",
    "stt.elevenlabs.language_code",
    "stt.elevenlabs.model_id",
    "stt.elevenlabs.tag_audio_events",
    "stt.enabled",
    "stt.groq.language",
    "stt.groq.model",
    "stt.language",
    "stt.local.initial_prompt",
    "stt.local.language",
    "stt.local.logprob_threshold",
    "stt.local.model",
    "stt.local.no_speech_prob_threshold",
    "stt.local.unload_after_idle_seconds",
    "stt.local.vad",
    "stt.local.vad_min_silence_ms",
    "stt.mistral.language",
    "stt.mistral.model",
    "stt.openai.language",
    "stt.openai.max_retries",
    "stt.openai.model",
    "stt.openai.streaming_model",
    "stt.openai.timeout",
    "stt.prompt",
    "stt.provider",
    "stt.providers",
    "stt.streaming",
    "stt.xai.language",
    "stt.xai.model",
    "telegram.allowed_chats",
    "telegram.channel_prompts",
    "telegram.extra.allow_cjk_rich_messages",
    "telegram.extra.dm_topic_auto_transfer",
    "telegram.extra.plain_drafts",
    "telegram.extra.rich_drafts",
    "telegram.extra.rich_messages",
    "telegram.reactions",
    "telemetry.shared_metrics.enabled",
    "telemetry.shared_metrics.endpoint",
    "telemetry.shared_metrics.send",
    "terminal.auto_source_bashrc",
    "terminal.backend",
    "terminal.client_env_passthrough",
    "terminal.container_cpu",
    "terminal.container_disk",
    "terminal.container_memory",
    "terminal.container_persistent",
    "terminal.cwd",
    "terminal.daemon_term_grace_seconds",
    "terminal.daytona_image",
    "terminal.degraded_mode",
    "terminal.docker_env",
    "terminal.docker_extra_args",
    "terminal.docker_forward_env",
    "terminal.docker_image",
    "terminal.docker_mount_cwd_to_workspace",
    "terminal.docker_network",
    "terminal.docker_run_as_host_user",
    "terminal.docker_shared_container_key",
    "terminal.docker_shm_size",
    "terminal.docker_snap_compat",
    "terminal.docker_volumes",
    "terminal.env_passthrough",
    "terminal.font_family",
    "terminal.home_mode",
    "terminal.lifetime_seconds",
    "terminal.modal_image",
    "terminal.modal_mode",
    "terminal.oneshot_completion_wait_seconds",
    "terminal.persistent_shell",
    "terminal.process_wait_auto_notify",
    "terminal.shell_init_files",
    "terminal.sync_back_max_bytes",
    "terminal.temp_dir",
    "terminal.timeout",
    "terminal.vercel_image",
    "terminal.vercel_runtime",
    "timeouts",
    "timezone",
    "tool_budget",
    "tool_loop_guardrails.hard_stop_after.exact_failure",
    "tool_loop_guardrails.hard_stop_after.idempotent_no_progress",
    "tool_loop_guardrails.hard_stop_after.same_tool_failure",
    "tool_loop_guardrails.hard_stop_enabled",
    "tool_loop_guardrails.loop_caps.max_subagents",
    "tool_loop_guardrails.loop_caps.max_web_searches",
    "tool_loop_guardrails.non_interactive_hard_stop_enabled",
    "tool_loop_guardrails.warn_after.exact_failure",
    "tool_loop_guardrails.warn_after.idempotent_no_progress",
    "tool_loop_guardrails.warn_after.same_tool_failure",
    "tool_loop_guardrails.warnings_enabled",
    "tool_output.max_bytes",
    "tool_output.max_line_length",
    "tool_output.max_lines",
    "tools.connectors.enabled",
    "tools.tool_search.defer",
    "tools.tool_search.enabled",
    "tools.tool_search.listing",
    "tools.tool_search.listing_max_tokens",
    "tools.tool_search.max_search_limit",
    "tools.tool_search.search_default_limit",
    "tools.tool_search.threshold_pct",
    "toolsets",
    "tts.deepinfra.model",
    "tts.deepinfra.voice",
    "tts.edge.voice",
    "tts.elevenlabs.model_id",
    "tts.elevenlabs.voice_id",
    "tts.gemini.audio_tags",
    "tts.gemini.model",
    "tts.gemini.persona_prompt_file",
    "tts.gemini.voice",
    "tts.keep_warm_seconds",
    "tts.kittentts.model",
    "tts.kittentts.voice",
    "tts.minimax.model",
    "tts.minimax.voice_id",
    "tts.mistral.model",
    "tts.mistral.voice_id",
    "tts.neutts.device",
    "tts.neutts.model",
    "tts.neutts.ref_audio",
    "tts.neutts.ref_text",
    "tts.openai.consent_attestation",
    "tts.openai.model",
    "tts.openai.pcm_sample_rate",
    "tts.openai.voice",
    "tts.piper.voice",
    "tts.provider",
    "tts.streaming.min_len",
    "tts.xai.auto_speech_tags",
    "tts.xai.bit_rate",
    "tts.xai.language",
    "tts.xai.optimize_streaming_latency",
    "tts.xai.sample_rate",
    "tts.xai.speed",
    "tts.xai.voice_id",
    "updates.auto_switch_parked_branch",
    "updates.backup_keep",
    "updates.check",
    "updates.non_interactive_local_changes",
    "updates.parked_branch_strategy",
    "updates.pre_update_backup",
    "updates.refresh_cua_driver",
    "vault.bitwarden.binary_path",
    "vault.bitwarden.enabled",
    "vault.key_storage",
    "vault.onepassword.account",
    "vault.onepassword.binary_path",
    "vault.onepassword.enabled",
    "vault.onepassword.service_account_token_env",
    "vertex.project_id",
    "vertex.region",
    "vision.embed_target_bytes",
    "vision.max_calls_per_image",
    "vision.replay_recent_images",
    "voice.auto_tts",
    "voice.auto_tts_mode",
    "voice.barge_in",
    "voice.barge_in_grace_seconds",
    "voice.barge_in_threshold_multiplier",
    "voice.beep_enabled",
    "voice.beep_volume",
    "voice.client_direct",
    "voice.gpt_live.instructions",
    "voice.gpt_live.model",
    "voice.gpt_live.voice",
    "voice.max_recording_seconds",
    "voice.record_key",
    "voice.silence_duration",
    "voice.silence_threshold",
    "voice.stop_phrases",
    "voice.submit_mode",
    "voice.thinking_sound",
    "voice.voice_chat_mode",
    "wake_word.capture",
    "wake_word.confirmation_frames",
    "wake_word.enabled",
    "wake_word.input_device",
    "wake_word.openwakeword.model",
    "wake_word.phrase",
    "wake_word.porcupine.keyword",
    "wake_word.profile_routing",
    "wake_word.provider",
    "wake_word.sensitivity",
    "wake_word.sherpa.model_dir",
    "wake_word.start_new_session",
    "wake_word.surface",
    "web.backend",
    "web.cache_enabled",
    "web.cache_exempt_hosts",
    "web.cache_ttl_minutes",
    "web.extract_backend",
    "web.extract_char_limit",
    "web.keyless_fallback",
    "web.keyless_rescue",
    "web.provider_tier",
    "web.search_backend",
    "webapp.enabled",
    "webapp.host",
    "webapp.port",
    "webapp.public_url",
    "whatsapp",
    "worktree",
    "worktree_sync",
    "worktrees.archive_dirty",
    "worktrees.archive_max_file_mb",
    "worktrees.archive_retention_days",
    "worktrees.install_state_retention_days",
    "worktrees.max_total_gb",
    "x_search.model",
    "x_search.reasoning_effort",
    "x_search.retries",
    "x_search.timeout_seconds",
];
