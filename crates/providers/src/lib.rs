//! Model provider layer: wire clients (chat completions, Anthropic messages, Responses), the
//! provider registry, `api_mode` resolution, named custom providers and `auxiliary.<task>` routing.
//!
//! This crate owns no CLI, terminal or gateway concerns, so the gateway, TUI RPC, ACP and desktop
//! front ends can all build model clients through it.
#![forbid(unsafe_code)]

pub mod api_mode;
pub mod auth_store;
pub mod aux_models;
pub mod auxiliary;
pub mod auxiliary_client;
pub mod auxiliary_recovery;
pub mod auxiliary_structured_output;
pub mod background;
pub mod billing_usage;
pub mod capabilities;
pub mod catalog;
mod catalog_data;
pub mod catalog_manifest;
pub mod catalog_metadata;
pub mod context_lengths;
pub mod custom;
pub mod delegation;
pub mod endpoint_probe;
pub mod fallback;
pub mod fast_mode;
mod fixture;
pub mod key_cmd;
pub mod live_catalog;
pub mod live_pricing;
pub mod model;
pub mod model_normalize;
pub mod model_picker_usage;
pub mod models_dev;
pub mod native;
pub mod nous_account;
pub mod oauth;
pub mod picker;
pub mod pool;
pub mod pricing;
pub mod pricing_mirror;
pub mod probes;
pub mod profiles;
pub mod prompt_cache;
pub mod prompt_cache_lifecycle;
pub mod provider_data;
pub mod registry;
pub mod request_policy;
pub mod request_trace;
pub mod route_settings;
pub mod tls;
pub mod transports;
pub mod usage_gauges;
pub mod usage_windows;

pub use api_mode::ApiMode;
pub use delegation::{ParentRoute, ResolvedChildRoute, resolve_child_model};
pub use fixture::{FixtureDelegation, FixtureModel};
pub use model::{ChatModel, Completions, Messages, Responses, summary_wire_body};
pub use registry::{Build, ProviderProfile, Transport};
