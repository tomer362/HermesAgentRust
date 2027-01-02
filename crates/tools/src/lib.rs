//! The model-facing tools: file, terminal, memory, skills, web and todo, plus the tool
//! registry ([`registry`]) and the dispatcher ([`dispatcher`]) that serves them to a turn.
//!
//! Command execution lives in the `hermes-exec` crate; [`terminal`] holds the tool policy.

pub mod arg_coercion;
pub mod arg_validation;
pub mod binary_extensions;
pub mod browser;
pub mod catalog;
pub mod checkpoints;
pub mod clarify;
pub mod command_runner;
pub mod computer_use;
pub mod connections;
pub mod connector_search;
pub mod cronjob_manage;
pub mod curator;
pub mod curator_backup;
pub mod curator_runner;
pub mod deepinfra_catalog;
pub mod deferral;
pub mod delegate_task;
pub mod delegation;
pub mod desktop_host;
pub mod desktop_project;
pub mod desktop_ui;
pub mod directory;
pub mod dispatcher;
pub mod documents;
pub mod edit_approval;
pub mod execute_code;
pub mod guest_challenge;
pub mod guest_identity;
pub mod hosted_connectors;
pub mod image_codec;
pub mod image_external;
pub mod image_generate;
pub mod image_krea;
pub mod kanban;
pub mod kanban_goal;
pub mod learning;
pub mod lint;
pub mod lsp;
pub mod lsp_diagnostics;
pub mod mcp;
pub mod media;
pub mod media_model_catalog;
pub mod media_providers;
pub mod memory_bounds;
pub mod memory_context;
pub mod memory_provider;
pub mod memory_query_rewrite;
pub mod memory_review;
pub mod memory_scope;
pub mod memory_spill;
pub mod memory_tool;
pub mod memory_turn;
pub mod messaging;
pub mod onboarding_guidance;
pub mod patch;
pub mod plugins;
pub mod portal_connectors;
pub mod post_setup;
pub use hermes_config::profile_config;
pub mod profile_store;
pub mod prompt_hooks;
pub mod read_file;
pub mod redact;
pub mod registry;
pub mod search_files;
pub mod session_export;
pub mod session_search;
pub mod setup_beat;
pub mod skill_ledger;
pub mod skill_linter;
pub mod skill_lock;
pub mod skill_manage;
pub mod skill_review;
pub mod skill_usage;
pub mod skill_view_dedup;
pub mod skills_admin;
pub mod skills_ast_audit;
pub mod skills_guard;
pub mod skills_hub;
pub mod skills_list;
pub mod skills_preprocessing;
pub mod skills_readiness;
pub mod skills_sync;
pub mod skills_tool;
pub mod speech;
pub mod speech_audio;
pub mod speech_command;
pub mod speech_delivery;
pub mod speech_local;
pub mod speech_streaming;
pub mod speech_tags;
pub mod speech_text;
pub mod speech_tts_streaming;
pub mod streaming_ws;
pub mod terminal;
pub mod threat_scan;
pub mod todo;
pub mod tool_names;
pub mod toolset_distributions;
pub mod toolset_scope;
pub mod video_generate;
pub mod video_output;
pub mod video_probe;
pub mod video_xai;
pub mod vision_analyze;
pub mod vision_history;
pub mod web;
pub mod workspace;
pub mod write_file;
pub mod x_search;

pub use dispatcher::{
    ExternalRequest, HERMES_AGENT_HELP_GUIDANCE, HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS,
    OPT_IN_TOOLSETS, PromptIdentity, SKILLS_GUIDANCE, TOOL_PIN_VERSION, ToolPinOutcome, Tools,
    cli_default_toolsets, join_prompt,
};
pub use media_providers::{
    DiscoveredMediaPlugin, EnvManagedGateway, ImageGenProvider, ImageGenRequest, ManagedGateway,
    ManagedRoute, MediaPluginKind, MediaProviderRegistry, NoManagedGateway, ProviderFailure,
    SttProvider, SttRequest, TtsProvider, TtsRequest, VideoGenProvider, VideoGenRequest,
};
pub use memory_provider::{
    MemoryManager, MemoryProvider, MemoryProviderInit, MemoryProviderRegistry, ProviderToolContext,
    RecallStatus,
};
pub use memory_turn::{CompositeTurnHooks, MemoryTurnHooks};
pub use registry::{ApprovalPolicy, EffectClass, ToolMetadata, Toolset};
