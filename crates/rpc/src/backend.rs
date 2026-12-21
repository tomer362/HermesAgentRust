//! Profile-backed turn runner: builds the profile's model and tool set and
//! drives the existing runtime turn loop.
//!
//! The RPC layer depends only on [`TurnRunner`]; tests and specialized hosts can
//! substitute another implementation, while the default [`ProfileBackend`]
//! composes `hermes-config`, `hermes-providers`, `hermes-tools`,
//! `hermes-sqlite` and `hermes-runtime` exactly as the CLI/gateway adapters do.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use hermes_config::model::ModelConfig;
use hermes_config::profile_config::{read_config, read_soul};
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_providers::{ApiMode, ChatModel, FixtureModel};
use hermes_providers::{auxiliary, custom as providers};
use hermes_runtime::compaction::CompactionPolicy;
use hermes_runtime::{Session, SteerQueue, TurnError, TurnInput, TurnLimits, run_turn_steered};
use hermes_sqlite::{SessionNotFound, SqliteSession};
use hermes_tools::dispatcher::platform_default_toolsets;
use hermes_tools::{PromptIdentity, Tools};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const DEFAULT_PLATFORM: &str = "tui";
const DEFAULT_MAX_MODEL_CALLS: usize = 32;
const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(3600);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteInfo {
    pub model: String,
    pub provider: String,
}

pub struct TurnRunRequest {
    pub session_id: SessionId,
    pub cwd: String,
    pub source: String,
    pub title: Option<String>,
    pub text: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub steer: SteerQueue,
}

#[derive(Default)]
pub struct TurnOutcome {
    pub response: String,
    pub usage: TokenUsage,
    pub model: String,
    pub provider: String,
    pub transcript: Option<Vec<Message>>,
}

pub struct TurnFailure {
    pub cancelled: bool,
    pub message: String,
    pub transcript: Option<Vec<Message>>,
}

impl TurnFailure {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            cancelled: false,
            message: message.into(),
            transcript: None,
        }
    }
}

#[async_trait]
pub trait TurnRunner: Send + Sync {
    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<TurnOutcome, TurnFailure>;

    /// Profile-default route used for session snapshots before a turn builds a model.
    fn route_info(&self) -> RouteInfo {
        RouteInfo::default()
    }
}

/// Default runner for one profile's `sessions.sqlite3` and config.
pub struct ProfileBackend {
    profile_root: PathBuf,
    fixture: Option<PathBuf>,
    platform: String,
    timeout: Duration,
}

impl ProfileBackend {
    pub fn new(profile_root: PathBuf) -> Self {
        Self {
            profile_root,
            fixture: None,
            platform: DEFAULT_PLATFORM.to_owned(),
            timeout: DEFAULT_TURN_TIMEOUT,
        }
    }

    pub fn with_fixture(mut self, fixture: PathBuf) -> Self {
        self.fixture = Some(fixture);
        self
    }

    pub fn with_platform(mut self, platform: impl Into<String>) -> Self {
        self.platform = platform.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn parse_config(&self) -> Result<ModelConfig, String> {
        let raw = read_config(&self.profile_root).map_err(|error| format!("{error:#}"))?;
        ModelConfig::parse(&raw).map_err(|error| format!("{error:#}"))
    }

    fn route_info_for_config(&self, config: &ModelConfig) -> RouteInfo {
        if self.fixture.is_some() {
            return RouteInfo {
                model: "(scripted fixture)".to_owned(),
                provider: "fixture".to_owned(),
            };
        }
        let custom = providers::main_route(config, None, None);
        let provider = custom
            .as_ref()
            .map(|route| route.provider.clone())
            .or_else(|| {
                config
                    .provider
                    .clone()
                    .filter(|name| !name.eq_ignore_ascii_case("auto"))
            })
            .unwrap_or_default();
        let model = config
            .model
            .clone()
            .or_else(|| custom.as_ref().and_then(|route| route.model.clone()))
            .unwrap_or_default();
        RouteInfo { model, provider }
    }
}

#[async_trait]
impl TurnRunner for ProfileBackend {
    fn route_info(&self) -> RouteInfo {
        self.parse_config()
            .map(|config| self.route_info_for_config(&config))
            .unwrap_or_default()
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> std::result::Result<TurnOutcome, TurnFailure> {
        let prepared = match self.prepare(&request).await {
            Ok(prepared) => prepared,
            Err(error) => return Err(TurnFailure::failed(format!("{error:#}"))),
        };
        let Prepared {
            mut session,
            mut model,
            tools,
            max_model_calls,
            compaction,
            route,
        } = prepared;
        let result = run_turn_steered(
            &mut session,
            &mut model,
            &tools,
            TurnInput::New(request.text.clone()),
            events,
            cancel.clone(),
            TurnLimits {
                max_model_calls,
                timeout: self.timeout,
                compaction: Some(compaction),
            },
            Some(&request.steer),
        )
        .await;
        let transcript = session.load().await.ok();
        let _ = hermes_sqlite::set_session_identity(
            self.profile_root.clone(),
            request.session_id.clone(),
            &request.source,
            Some(&request.cwd),
        )
        .await;
        match result {
            Ok(committed) => Ok(TurnOutcome {
                response: committed.response,
                usage: TokenUsage::default(),
                model: route.model,
                provider: route.provider,
                transcript,
            }),
            Err(error) => {
                let cancelled = matches!(error, TurnError::Cancelled) || cancel.is_cancelled();
                Err(TurnFailure {
                    cancelled,
                    message: if cancelled {
                        "turn cancelled".to_owned()
                    } else {
                        error.to_string()
                    },
                    transcript,
                })
            }
        }
    }
}

struct Prepared {
    session: SqliteSession,
    model: ChatModel,
    tools: Tools,
    max_model_calls: usize,
    compaction: CompactionPolicy,
    route: RouteInfo,
}

impl ProfileBackend {
    async fn prepare(&self, request: &TurnRunRequest) -> Result<Prepared> {
        let root = self.profile_root.clone();
        let session =
            match SqliteSession::open(root.clone(), request.session_id.clone(), true).await {
                Ok(session) => session,
                Err(error) if error.as_ref().downcast_ref::<SessionNotFound>().is_some() => {
                    SqliteSession::open(root.clone(), request.session_id.clone(), false)
                        .await
                        .map_err(anyhow::Error::from_boxed)
                        .context("open session")?
                }
                Err(error) => {
                    return Err(anyhow::Error::from_boxed(error).context("resume session"));
                }
            };

        let raw_config = read_config(&root).context("read selected profile config")?;
        let mut config = ModelConfig::parse(&raw_config).context("parse profile model settings")?;
        let explicit_provider = request
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_owned);
        if let Some(provider) = &explicit_provider {
            config.provider = Some(provider.clone());
        }
        let custom = providers::main_route(&config, None, None);
        let builtin = if custom.is_none() {
            match explicit_provider.as_deref() {
                Some(provider) => providers::builtin_route(provider)
                    .map_err(anyhow::Error::msg)
                    .context("resolve provider override")?,
                None => None,
            }
        } else {
            None
        };
        let route = custom.or(builtin);
        let route = route.map(|route| route.with_session_id(Some(request.session_id.as_str())));

        let model_name = if self.fixture.is_some() {
            "(scripted fixture)".to_owned()
        } else {
            request
                .model
                .clone()
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty())
                .or_else(|| config.model.clone())
                .or_else(|| route.as_ref().and_then(|route| route.model.clone()))
                .context("set model.default in the selected profile")?
        };
        let provider_name = if self.fixture.is_some() {
            Some("fixture".to_owned())
        } else {
            route
                .as_ref()
                .map(|route| route.provider.clone())
                .or_else(|| {
                    config
                        .provider
                        .clone()
                        .filter(|name| !name.eq_ignore_ascii_case("auto"))
                })
        };

        if let Some(title) = request
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            && session.title().await.ok().flatten().is_none()
        {
            // A duplicate title is refused by the store; the create path keeps the
            // pending title rather than failing the first turn.
            let _ = session.set_title(title.to_owned()).await;
        }

        let toolsets = platform_default_toolsets(&raw_config, &self.platform)
            .context("resolve platform toolsets")?;
        let mut tools = Tools::new(self.fixture.is_some(), &toolsets, None, &root);

        let soul = read_soul(&root).context("read profile SOUL.md")?;
        let static_system_prefix = tools.static_system_prefix(soul.as_deref());
        let identity = PromptIdentity::new(
            Some(model_name.clone()),
            provider_name.clone(),
            &self.platform,
        );
        tools.set_prompt_identity(identity);
        if let Some(pin) =
            hermes_sqlite::stored_session_tool_pin(root.clone(), request.session_id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read session tools pin")?
        {
            let outcome = tools
                .apply_tool_pin(Some(&pin))
                .map_err(anyhow::Error::new)
                .context("restore session tools pin")?;
            if let Some(persist) = outcome.persist {
                hermes_sqlite::pin_session_tool_pin(
                    root.clone(),
                    request.session_id.clone(),
                    persist,
                )
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("persist session tools pin")?;
            }
        }
        let system_prompt =
            match hermes_sqlite::stored_system_prompt(root.clone(), request.session_id.clone())
                .await
                .map_err(anyhow::Error::from_boxed)
                .context("read stored session system prompt")?
            {
                Some(stored) => Some(stored),
                None => {
                    let fresh = tools
                        .rebuilt_system_prompt_with_soul(soul)
                        .or_else(|| tools.system_prompt(None))
                        .filter(|prompt| !prompt.is_empty());
                    match fresh {
                        Some(fresh) => Some(
                            hermes_sqlite::pin_system_prompt(
                                root.clone(),
                                request.session_id.clone(),
                                fresh,
                            )
                            .await
                            .map_err(anyhow::Error::from_boxed)
                            .context("persist session system prompt")?,
                        ),
                        None => None,
                    }
                }
            };
        let definitions = tools.definitions().context("build tool definitions")?;
        let model = if let Some(fixture) = &self.fixture {
            ChatModel::Fixture(FixtureModel::open(fixture)?)
        } else {
            let base_url = route
                .as_ref()
                .map(|route| route.base_url.clone())
                .or_else(|| config.base_url.clone())
                .context("set model.base_url in the selected profile")?;
            let mode = match route.as_ref() {
                Some(route) => route.mode,
                None => ApiMode::resolve(None, config.api_mode.as_deref(), &base_url)?,
            };
            let main_reasoning = config.reasoning_for_model(&model_name);
            let built = providers::build(providers::Build {
                base_url: &base_url,
                model: model_name.clone(),
                mode,
                stream: true,
                definitions,
                session_system_prompt: system_prompt.clone(),
                system_prompt,
                static_system_prefix,
                provider: provider_name.as_deref(),
                session_source: Some(&request.source),
                custom_providers: Some(&config.custom_providers),
                cache_ttl: config.cache_ttl,
                route_ttl_ceilings: &config.route_ttl_ceilings,
                reasoning: main_reasoning,
            })?;
            let built = match &route {
                Some(route) => providers::finish(built, route)?,
                None => built,
            };
            let pool_key =
                hermes_providers::pool::route_pool_key(config.provider.as_deref(), route.as_ref());
            let built =
                built.with_pool(hermes_providers::pool::lease(&root, pool_key.as_deref()))?;
            auxiliary::apply_for(
                &root,
                Some(request.session_id.as_str()),
                built,
                &model_name,
                &config.compression,
                &config.custom_providers,
            )
        };
        let max_model_calls = config.max_turns.unwrap_or(DEFAULT_MAX_MODEL_CALLS);
        let compression = &config.compression;
        let defaults = CompactionPolicy::default();
        let mut compaction = CompactionPolicy {
            enabled: compression.enabled.unwrap_or(true),
            threshold_percent: compression.threshold.unwrap_or(defaults.threshold_percent),
            threshold_tokens_cap: compression.threshold_tokens,
            protect_first_n: compression
                .protect_first_n
                .unwrap_or(defaults.protect_first_n),
            protect_last_n: compression
                .protect_last_n
                .unwrap_or(defaults.protect_last_n),
            abort_on_summary_failure: compression.abort_on_summary_failure.unwrap_or(false),
            context_length: config.context_length.unwrap_or(defaults.context_length),
            max_tokens: config.max_tokens,
            today: chrono::Local::now().format("%Y-%m-%d").to_string(),
            ..defaults
        };
        compaction.archive_root = Some(self.profile_root.clone());
        Ok(Prepared {
            session,
            model,
            tools,
            max_model_calls,
            compaction,
            route: RouteInfo {
                model: model_name,
                provider: provider_name.unwrap_or_default(),
            },
        })
    }
}
