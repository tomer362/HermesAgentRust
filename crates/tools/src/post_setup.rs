//! Provider catalog and post-setup hooks for `hermes tools`.
//!
//! Mirrors the bounded parts of upstream `hermes_cli/tools_config.py` (`TOOL_CATEGORIES`
//! provider rows), `hermes_cli/tools_config_post_setup.py` (valid keys, hooks and the
//! install-on-enable predicate) and `hermes_cli/tools_config_cua.py` (cua-driver lookup).
//! This port drives an operator-configured CDP browser and injects desktop computer-use
//! backends, so the hooks check local prerequisites and print actionable hints instead of
//! downloading Python/npm payloads it cannot run. See `docs/parity/TOOLS_CONFIG_UI_PARITY.md`.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use hermes_config::browser::{BrowserSettings, ComputerUseSettings};
use hermes_config::credentials::ProfileEnv;
use hermes_providers::oauth::store;
use hermes_providers::pool::{Pool, Strategy};
use serde_json::Value;

/// The upstream post-setup allowlist (`valid_post_setup_keys()` in
/// `tools_config_post_setup.py`), sorted so error messages are stable.
pub const POST_SETUP_KEYS: [&str; 10] = [
    "browserbase",
    "chromium",
    "cua_driver",
    "ddgs",
    "faster_whisper",
    "kittentts",
    "lightpanda",
    "openai_codex",
    "piper",
    "xai_grok",
];

pub const LIGHTPANDA_INSTALL_URL: &str =
    "https://lightpanda.io/docs/run-locally/installation/one-liner";
pub const LIGHTPANDA_INSTALL_HINT: &str = "Install Lightpanda from https://lightpanda.io/docs/run-locally/installation/one-liner and make sure `lightpanda` is on PATH";

#[derive(Clone, Copy, Debug)]
pub struct EnvPrompt {
    pub key: &'static str,
    pub label: &'static str,
    pub url: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderRow {
    pub name: &'static str,
    pub badge: &'static str,
    pub tag: &'static str,
    pub env: &'static [EnvPrompt],
    /// Dotted config paths (all string leaves) written when the row is selected.
    pub config: &'static [(&'static str, &'static str)],
    pub post_setup: Option<&'static str>,
}

#[derive(Clone, Copy, Debug)]
pub struct Category {
    pub toolset: &'static str,
    pub title: &'static str,
    pub note: &'static str,
    pub providers: &'static [ProviderRow],
}

const fn row(
    name: &'static str,
    badge: &'static str,
    tag: &'static str,
    env: &'static [EnvPrompt],
    config: &'static [(&'static str, &'static str)],
    post_setup: Option<&'static str>,
) -> ProviderRow {
    ProviderRow {
        name,
        badge,
        tag,
        env,
        config,
        post_setup,
    }
}

const FIRECRAWL_KEY: EnvPrompt = EnvPrompt {
    key: "FIRECRAWL_API_KEY",
    label: "Firecrawl API key",
    url: "https://www.firecrawl.dev/app/api-keys",
};
const TAVILY_KEY: EnvPrompt = EnvPrompt {
    key: "TAVILY_API_KEY",
    label: "Tavily API key",
    url: "https://app.tavily.com",
};
const EXA_KEY: EnvPrompt = EnvPrompt {
    key: "EXA_API_KEY",
    label: "Exa API key",
    url: "https://exa.ai",
};
const PARALLEL_KEY: EnvPrompt = EnvPrompt {
    key: "PARALLEL_API_KEY",
    label: "Parallel API key",
    url: "https://parallel.ai",
};
const PERPLEXITY_KEY: EnvPrompt = EnvPrompt {
    key: "PERPLEXITY_API_KEY",
    label: "Perplexity API key",
    url: "https://www.perplexity.ai/settings/api",
};
const XAI_KEY: EnvPrompt = EnvPrompt {
    key: "XAI_API_KEY",
    label: "xAI API key",
    url: "https://console.x.ai/",
};
const FAL_KEY: EnvPrompt = EnvPrompt {
    key: "FAL_KEY",
    label: "FAL API key",
    url: "https://fal.ai/dashboard/keys",
};
const OPENAI_KEY: EnvPrompt = EnvPrompt {
    key: "OPENAI_API_KEY",
    label: "OpenAI API key",
    url: "https://platform.openai.com/api-keys",
};
const VOICE_OPENAI_KEY: EnvPrompt = EnvPrompt {
    key: "VOICE_TOOLS_OPENAI_KEY",
    label: "OpenAI API key (TTS/STT)",
    url: "https://platform.openai.com/api-keys",
};
const ELEVENLABS_KEY: EnvPrompt = EnvPrompt {
    key: "ELEVENLABS_API_KEY",
    label: "ElevenLabs API key",
    url: "https://elevenlabs.io/app/settings/api-keys",
};
const GEMINI_KEY: EnvPrompt = EnvPrompt {
    key: "GEMINI_API_KEY",
    label: "Gemini API key",
    url: "https://aistudio.google.com/app/apikey",
};
const MINIMAX_KEY: EnvPrompt = EnvPrompt {
    key: "MINIMAX_API_KEY",
    label: "MiniMax API key",
    url: "https://platform.minimax.io",
};
const GROQ_KEY: EnvPrompt = EnvPrompt {
    key: "GROQ_API_KEY",
    label: "Groq API key",
    url: "https://console.groq.com/keys",
};
const MISTRAL_KEY: EnvPrompt = EnvPrompt {
    key: "MISTRAL_API_KEY",
    label: "Mistral API key",
    url: "https://console.mistral.ai/",
};
const DEEPINFRA_KEY: EnvPrompt = EnvPrompt {
    key: "DEEPINFRA_API_KEY",
    label: "DeepInfra API key",
    url: "https://deepinfra.com/dash/api_keys",
};
const OPENROUTER_KEY: EnvPrompt = EnvPrompt {
    key: "OPENROUTER_API_KEY",
    label: "OpenRouter API key",
    url: "https://openrouter.ai/keys",
};
const KREA_KEY: EnvPrompt = EnvPrompt {
    key: "KREA_API_KEY",
    label: "Krea API key",
    url: "https://www.krea.ai/settings/api-tokens",
};

const WEB_ROWS: [ProviderRow; 7] = [
    row(
        "DuckDuckGo (built in)",
        "free",
        "No API key required. DuckDuckGo enforces server-side rate limits.",
        &[],
        &[("web.backend", "ddgs")],
        Some("ddgs"),
    ),
    row(
        "Firecrawl",
        "paid",
        "Cloud search and extract",
        &[FIRECRAWL_KEY],
        &[("web.backend", "firecrawl")],
        None,
    ),
    row(
        "Tavily",
        "paid",
        "Search and extract",
        &[TAVILY_KEY],
        &[("web.backend", "tavily")],
        None,
    ),
    row(
        "Exa",
        "paid",
        "Semantic search and extract",
        &[EXA_KEY],
        &[("web.backend", "exa")],
        None,
    ),
    row(
        "Parallel",
        "paid",
        "Search and extract",
        &[PARALLEL_KEY],
        &[("web.backend", "parallel")],
        None,
    ),
    row(
        "Perplexity",
        "paid",
        "Search",
        &[PERPLEXITY_KEY],
        &[("web.backend", "perplexity")],
        None,
    ),
    row(
        "xAI Web Search",
        "paid",
        "Uses xAI Grok OAuth or XAI_API_KEY",
        &[],
        &[("web.backend", "xai")],
        Some("xai_grok"),
    ),
];

const IMAGE_ROWS: [ProviderRow; 3] = [
    row(
        "FAL.ai",
        "paid",
        "FAL image generation",
        &[FAL_KEY],
        &[("image_gen.provider", "fal")],
        None,
    ),
    row(
        "OpenAI",
        "paid",
        "OpenAI GPT Image",
        &[OPENAI_KEY],
        &[("image_gen.provider", "openai")],
        None,
    ),
    row(
        "Krea",
        "paid",
        "Krea 3 and Krea 2 image generation",
        &[KREA_KEY],
        &[("image_gen.provider", "krea")],
        None,
    ),
];

const VIDEO_ROWS: [ProviderRow; 3] = [
    row(
        "FAL.ai",
        "paid",
        "FAL video generation",
        &[FAL_KEY],
        &[("video_gen.provider", "fal")],
        None,
    ),
    row(
        "xAI Grok Imagine",
        "paid",
        "Uses xAI Grok OAuth or XAI_API_KEY",
        &[],
        &[("video_gen.provider", "xai")],
        Some("xai_grok"),
    ),
    row(
        "OpenRouter",
        "paid",
        "OpenRouter video generation",
        &[OPENROUTER_KEY],
        &[("video_gen.provider", "openrouter")],
        None,
    ),
];

const TTS_ROWS: [ProviderRow; 8] = [
    row(
        "Microsoft Edge TTS",
        "recommended - free",
        "No API key needed",
        &[],
        &[("tts.provider", "edge")],
        None,
    ),
    row(
        "OpenAI TTS",
        "paid",
        "High quality voices",
        &[VOICE_OPENAI_KEY],
        &[("tts.provider", "openai")],
        None,
    ),
    row(
        "ElevenLabs",
        "paid",
        "Most natural voices",
        &[ELEVENLABS_KEY],
        &[("tts.provider", "elevenlabs")],
        None,
    ),
    row(
        "xAI TTS",
        "paid",
        "Uses xAI Grok OAuth or XAI_API_KEY",
        &[],
        &[("tts.provider", "xai")],
        Some("xai_grok"),
    ),
    row(
        "Google Gemini TTS",
        "preview",
        "Prebuilt voices",
        &[GEMINI_KEY],
        &[("tts.provider", "gemini")],
        None,
    ),
    row(
        "MiniMax TTS",
        "paid",
        "MiniMax speech synthesis",
        &[MINIMAX_KEY],
        &[("tts.provider", "minimax")],
        None,
    ),
    row(
        "Mistral (Voxtral TTS)",
        "paid",
        "Multilingual, native Opus",
        &[MISTRAL_KEY],
        &[("tts.provider", "mistral")],
        None,
    ),
    row(
        "DeepInfra TTS",
        "paid",
        "Chatterbox, Qwen3-TTS — pin a model under tts.deepinfra.model",
        &[DEEPINFRA_KEY],
        &[("tts.provider", "deepinfra")],
        None,
    ),
];

const STT_ROWS: [ProviderRow; 7] = [
    row(
        "Local command",
        "free - local",
        "Runs HERMES_LOCAL_STT_COMMAND or stt.providers.<name>",
        &[],
        &[("stt.provider", "local_command")],
        None,
    ),
    row(
        "OpenAI",
        "paid",
        "whisper-1, gpt-4o-transcribe",
        &[VOICE_OPENAI_KEY],
        &[("stt.provider", "openai")],
        None,
    ),
    row(
        "Groq",
        "free tier",
        "whisper-large-v3-turbo",
        &[GROQ_KEY],
        &[("stt.provider", "groq")],
        None,
    ),
    row(
        "xAI",
        "paid",
        "Uses xAI Grok OAuth or XAI_API_KEY",
        &[],
        &[("stt.provider", "xai")],
        Some("xai_grok"),
    ),
    row(
        "ElevenLabs Scribe",
        "paid",
        "Scribe transcription",
        &[ELEVENLABS_KEY],
        &[("stt.provider", "elevenlabs")],
        None,
    ),
    row(
        "Mistral Voxtral",
        "paid",
        "Multilingual transcription",
        &[MISTRAL_KEY],
        &[("stt.provider", "mistral")],
        None,
    ),
    row(
        "DeepInfra",
        "paid",
        "DeepInfra transcription",
        &[DEEPINFRA_KEY],
        &[("stt.provider", "deepinfra")],
        None,
    ),
];

const X_SEARCH_ROWS: [ProviderRow; 2] = [
    row(
        "xAI Grok OAuth (SuperGrok / Premium+)",
        "subscription",
        "Browser login at accounts.x.ai - no API key required",
        &[],
        &[],
        Some("xai_grok"),
    ),
    row(
        "xAI API key",
        "paid",
        "Direct xAI API billing via XAI_API_KEY",
        &[XAI_KEY],
        &[],
        None,
    ),
];

const BROWSER_ROWS: [ProviderRow; 2] = [
    row(
        "Local Browser",
        "recommended - free",
        "Drives a configured CDP endpoint in this port",
        &[],
        &[("browser.engine", "auto")],
        Some("chromium"),
    ),
    row(
        "Lightpanda",
        "free - local - no Chromium",
        "Zig headless browser spawned by Hermes",
        &[],
        &[("browser.engine", "lightpanda")],
        Some("lightpanda"),
    ),
];

const COMPUTER_USE_ROWS: [ProviderRow; 1] = [row(
    "cua-driver (background)",
    "recommended - free - local",
    "Background computer use via cua-driver",
    &[],
    &[],
    Some("cua_driver"),
)];

const VISION_ROWS: [ProviderRow; 2] = [
    row(
        "Auto",
        "recommended",
        "Use your main model / aggregator fallback",
        &[],
        &[],
        None,
    ),
    row(
        "OpenRouter",
        "paid",
        "Explicit OpenRouter vision key",
        &[OPENROUTER_KEY],
        &[],
        None,
    ),
];

const CATEGORIES: [Category; 9] = [
    Category {
        toolset: "web",
        title: "Web Search & Extract",
        note: "Choose the search/extract backend written to web.backend.",
        providers: &WEB_ROWS,
    },
    Category {
        toolset: "image_gen",
        title: "Image Generation",
        note: "Choose the image provider written to image_gen.provider.",
        providers: &IMAGE_ROWS,
    },
    Category {
        toolset: "video_gen",
        title: "Video Generation",
        note: "Choose the video provider written to video_gen.provider.",
        providers: &VIDEO_ROWS,
    },
    Category {
        toolset: "tts",
        title: "Text-to-Speech",
        note: "Choose the speech provider written to tts.provider.",
        providers: &TTS_ROWS,
    },
    Category {
        toolset: "stt",
        title: "Speech-to-Text",
        note: "Choose the transcription provider written to stt.provider.",
        providers: &STT_ROWS,
    },
    Category {
        toolset: "x_search",
        title: "X (Twitter) Search",
        note: "x_search uses xAI credentials (Grok OAuth or XAI_API_KEY).",
        providers: &X_SEARCH_ROWS,
    },
    Category {
        toolset: "browser",
        title: "Browser Automation",
        note: "This port drives a configured CDP endpoint; the engine setting is kept for parity.",
        providers: &BROWSER_ROWS,
    },
    Category {
        toolset: "computer_use",
        title: "Computer Use",
        note: "cua-driver is the external desktop backend; this port injects backends in hosts/tests.",
        providers: &COMPUTER_USE_ROWS,
    },
    Category {
        toolset: "vision",
        title: "Vision / Image Analysis",
        note: "Vision auto-detects an authenticated provider or uses an explicit key.",
        providers: &VISION_ROWS,
    },
];

/// Provider configuration categories keyed by toolset name.
pub fn category(toolset: &str) -> Option<&'static Category> {
    CATEGORIES
        .iter()
        .find(|category| category.toolset == toolset)
}

/// The upstream post-setup keys, sorted.
pub fn valid_post_setup_keys() -> &'static [&'static str] {
    &POST_SETUP_KEYS
}

pub fn is_valid_post_setup_key(key: &str) -> bool {
    POST_SETUP_KEYS.contains(&key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostSetupOutcome {
    /// The hook ran and the prerequisite/credential check is satisfied.
    Ready,
    /// The hook ran but the user still needs to install or sign in.
    NeedsSetup,
    /// The provider/runtime this hook belongs to is not ported (no download performed).
    Unavailable,
}

/// Injectable context for a hook: profile root, environment lookup and output sink.
pub struct PostSetupContext<'a> {
    pub profile: &'a Path,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub out: &'a mut dyn Write,
}

fn read_env(profile: &Path, env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    let profile_env = ProfileEnv::load(profile);
    profile_env
        .resolve(name, |key| env(key))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn write_line(out: &mut dyn Write, text: &str) -> Result<(), String> {
    writeln!(out, "{text}").map_err(|error| error.to_string())?;
    out.flush().map_err(|error| error.to_string())
}

fn info(out: &mut dyn Write, text: &str) -> Result<(), String> {
    write_line(out, &format!("    {text}"))
}

fn success(out: &mut dyn Write, text: &str) -> Result<(), String> {
    write_line(out, &format!("    \u{2713} {text}"))
}

fn warning(out: &mut dyn Write, text: &str) -> Result<(), String> {
    write_line(out, &format!("    \u{26a0} {text}"))
}

fn expand_home(path: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let path = path.trim();
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = env("HOME")
            .or_else(|| env("USERPROFILE"))
            .filter(|home| !home.trim().is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
    }
}

fn command_candidates(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Vec<OsString> {
    #[cfg(windows)]
    {
        let mut candidates = vec![OsString::from(name)];
        let extensions = env("PATHEXT")
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_owned())
            .to_ascii_lowercase();
        for extension in extensions.split(';').filter(|entry| !entry.is_empty()) {
            let extension = if extension.starts_with('.') {
                extension.to_owned()
            } else {
                format!(".{extension}")
            };
            candidates.push(OsString::from(format!("{name}{extension}")));
        }
        candidates
    }
    #[cfg(not(windows))]
    {
        let _ = env;
        vec![OsString::from(name)]
    }
}

/// Resolve an executable name on `PATH` (honouring `PATHEXT` on Windows). A command with a
/// path separator is checked directly.
pub fn resolve_executable(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let candidate = expand_home(name, env);
    if name.contains('/') || name.contains('\\') {
        return is_executable_file(&candidate).then_some(candidate);
    }
    let path = env("PATH")?;
    for directory in std::env::split_paths(&path) {
        if directory.as_os_str().is_empty() {
            continue;
        }
        for file in command_candidates(name, env) {
            let full = directory.join(&file);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn find_lightpanda_binary(profile: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let _ = (profile, env);
        None
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = resolve_executable("lightpanda", env) {
            return Some(found);
        }
        let home = env("HOME")
            .or_else(|| env("USERPROFILE"))
            .filter(|home| !home.trim().is_empty())
            .map(PathBuf::from);
        let mut candidates = Vec::new();
        if let Some(home) = home {
            candidates.push(home.join(".lightpanda").join("lightpanda"));
            candidates.push(home.join(".local").join("bin").join("lightpanda"));
        }
        candidates.push(profile.join("bin").join("lightpanda"));
        candidates.into_iter().find(|path| is_executable_file(path))
    }
}

fn chromium_executable(
    profile: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>, String> {
    let source = crate::profile_config::read_config(profile).map_err(|error| error.to_string())?;
    let settings = BrowserSettings::parse(&source).map_err(|error| error.to_string())?;
    if !settings.executable_path.trim().is_empty() {
        let configured = expand_home(&settings.executable_path, env);
        return Ok(is_executable_file(&configured).then_some(configured));
    }
    for name in ["BROWSER_EXECUTABLE_PATH", "AGENT_BROWSER_EXECUTABLE_PATH"] {
        if let Some(configured) = read_env(profile, env, name) {
            let candidate = expand_home(&configured, env);
            return Ok(is_executable_file(&candidate).then_some(candidate));
        }
    }
    for command in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "chrome",
        "chrome.exe",
        "msedge",
    ] {
        if let Some(found) = resolve_executable(command, env) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn configured_cdp_endpoint(profile: &Path, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    if let Some(value) = read_env(profile, env, "BROWSER_CDP_URL") {
        return Some(value);
    }
    let source = crate::profile_config::read_config(profile).ok()?;
    let settings = BrowserSettings::parse(&source).ok()?;
    let value = settings.cdp_url.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

/// Resolve the cua-driver command (`HERMES_CUA_DRIVER_CMD` or `cua-driver` on PATH).
pub fn cua_driver_command(
    profile: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>, String> {
    let override_cmd = read_env(profile, env, "HERMES_CUA_DRIVER_CMD");
    let command = override_cmd.as_deref().unwrap_or("cua-driver");
    let resolved = resolve_executable(command, env);
    if override_cmd.is_some() && resolved.is_none() {
        return Err(format!(
            "HERMES_CUA_DRIVER_CMD does not resolve to an executable: {command}"
        ));
    }
    Ok(resolved)
}

/// Whether the cua-driver install side-effect is satisfied (`_cua_driver_install_ready`).
pub fn cua_driver_installed(profile: &Path, env: &dyn Fn(&str) -> Option<String>) -> bool {
    matches!(cua_driver_command(profile, env), Ok(Some(_)))
}

fn state_has_token(state: &Value) -> bool {
    let nonempty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    nonempty(state.get("access_token"))
        || nonempty(state.get("agent_key"))
        || nonempty(
            state
                .get("tokens")
                .and_then(|tokens| tokens.get("access_token")),
        )
        || nonempty(state.get("refresh_token"))
        || nonempty(
            state
                .get("tokens")
                .and_then(|tokens| tokens.get("refresh_token")),
        )
}

fn auth_provider_present(profile: &Path, provider: &str) -> bool {
    if store::load_provider_state(profile, provider).is_some_and(|state| state_has_token(&state)) {
        return true;
    }
    Pool::load(profile, provider, Strategy::for_profile(profile, provider))
        .is_ok_and(|pool| !pool.is_empty())
}

fn codex_credentials_present(profile: &Path, env: &dyn Fn(&str) -> Option<String>) -> bool {
    let _ = env;
    auth_provider_present(profile, "openai-codex")
}

fn hook_chromium(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    let configured = crate::profile_config::read_config(ctx.profile)
        .ok()
        .and_then(|source| BrowserSettings::parse(&source).ok())
        .map(|settings| settings.executable_path)
        .unwrap_or_default();
    match chromium_executable(ctx.profile, ctx.env)? {
        Some(path) => {
            success(ctx.out, &format!("Chromium ready: {}", path.display()))?;
            Ok(PostSetupOutcome::Ready)
        }
        None => {
            if !configured.trim().is_empty() {
                warning(
                    ctx.out,
                    &format!(
                        "browser.executable_path is set to {configured}, which is not a browser on this machine: fix the path, or clear it."
                    ),
                )?;
            } else {
                warning(
                    ctx.out,
                    "Chromium is not installed: install Chromium or set browser.executable_path.",
                )?;
            }
            info(
                ctx.out,
                "This port drives a configured CDP endpoint: set browser.cdp_url or BROWSER_CDP_URL.",
            )?;
            info(ctx.out, "Retry with: hermes tools post-setup chromium")?;
            Ok(PostSetupOutcome::NeedsSetup)
        }
    }
}

fn hook_lightpanda(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    match find_lightpanda_binary(ctx.profile, ctx.env) {
        Some(path) => {
            success(ctx.out, &format!("Lightpanda found: {}", path.display()))?;
            Ok(PostSetupOutcome::Ready)
        }
        None => {
            warning(
                ctx.out,
                "lightpanda binary not found on PATH, ~/.lightpanda or ~/.local/bin",
            )?;
            info(ctx.out, LIGHTPANDA_INSTALL_HINT)?;
            if cfg!(windows) {
                info(
                    ctx.out,
                    "Lightpanda has no native Windows build; run Hermes under WSL2.",
                )?;
            }
            Ok(PostSetupOutcome::NeedsSetup)
        }
    }
}

fn hook_browserbase(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    if configured_cdp_endpoint(ctx.profile, ctx.env).is_some() {
        success(ctx.out, "browser_exec ready (CDP endpoint configured)")?;
        Ok(PostSetupOutcome::Ready)
    } else {
        warning(
            ctx.out,
            "browser-harness is not bundled with this port; browser_exec uses a configured CDP endpoint.",
        )?;
        info(
            ctx.out,
            "Set browser.cdp_url in config.yaml or BROWSER_CDP_URL in the profile .env.",
        )?;
        Ok(PostSetupOutcome::NeedsSetup)
    }
}

fn hook_cua_driver(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    match cua_driver_command(ctx.profile, ctx.env) {
        Ok(Some(path)) => {
            success(ctx.out, &format!("cua-driver found: {}", path.display()))?;
            Ok(PostSetupOutcome::Ready)
        }
        Ok(None) => {
            warning(ctx.out, "cua-driver binary not found on PATH")?;
            info(
                ctx.out,
                "This port does not bundle cua-driver or its desktop transport; install cua-driver or set HERMES_CUA_DRIVER_CMD.",
            )?;
            info(ctx.out, "Retry with: hermes tools post-setup cua_driver")?;
            Ok(PostSetupOutcome::NeedsSetup)
        }
        Err(error) => {
            warning(ctx.out, &error)?;
            info(
                ctx.out,
                "Fix or unset HERMES_CUA_DRIVER_CMD before running computer-use setup.",
            )?;
            info(ctx.out, "Retry with: hermes tools post-setup cua_driver")?;
            Ok(PostSetupOutcome::NeedsSetup)
        }
    }
}

fn hook_xai_grok(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    if auth_provider_present(ctx.profile, "xai-oauth") {
        success(
            ctx.out,
            "xAI will use your xAI Grok OAuth (SuperGrok / Premium+) credentials",
        )?;
        return Ok(PostSetupOutcome::Ready);
    }
    if read_env(ctx.profile, ctx.env, "XAI_API_KEY").is_some() {
        success(ctx.out, "xAI will use your existing XAI_API_KEY")?;
        return Ok(PostSetupOutcome::Ready);
    }
    warning(
        ctx.out,
        "xAI needs credentials. Run later: hermes auth add xai-oauth   (or set XAI_API_KEY)",
    )?;
    Ok(PostSetupOutcome::NeedsSetup)
}

fn hook_openai_codex(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    if codex_credentials_present(ctx.profile, ctx.env) {
        success(
            ctx.out,
            "Image generation will use your existing Codex/ChatGPT OAuth credentials",
        )?;
        return Ok(PostSetupOutcome::Ready);
    }
    info(
        ctx.out,
        "No terminal to sign in from. Run: hermes auth add openai-codex",
    )?;
    Ok(PostSetupOutcome::NeedsSetup)
}

fn hook_ddgs(ctx: &mut PostSetupContext<'_>) -> Result<PostSetupOutcome, String> {
    success(
        ctx.out,
        "DuckDuckGo web search is built in (no package install needed).",
    )?;
    info(
        ctx.out,
        "No API key required. DuckDuckGo enforces server-side rate limits.",
    )?;
    info(
        ctx.out,
        "Pair with an extract provider if you also need web_extract.",
    )?;
    Ok(PostSetupOutcome::Ready)
}

fn hook_unported(
    ctx: &mut PostSetupContext<'_>,
    label: &str,
    hint: &str,
) -> Result<PostSetupOutcome, String> {
    warning(
        ctx.out,
        &format!("{label} is not available in this port; no download was attempted."),
    )?;
    info(ctx.out, hint)?;
    info(ctx.out, "Retry with: hermes tools")?;
    Ok(PostSetupOutcome::Unavailable)
}

/// Run one post-setup hook, writing its human-readable report to `ctx.out`.
/// Unknown keys return an error; the command/UI validate with [`is_valid_post_setup_key`]
/// first and report exit code 2.
pub fn run_post_setup(
    ctx: &mut PostSetupContext<'_>,
    key: &str,
) -> Result<PostSetupOutcome, String> {
    match key {
        "chromium" => hook_chromium(ctx),
        "lightpanda" => hook_lightpanda(ctx),
        "browserbase" => hook_browserbase(ctx),
        "cua_driver" => hook_cua_driver(ctx),
        "xai_grok" => hook_xai_grok(ctx),
        "openai_codex" => hook_openai_codex(ctx),
        "faster_whisper" => hook_unported(
            ctx,
            "faster-whisper (local STT)",
            "Configure a cloud STT provider instead: openai, groq, mistral, xai, elevenlabs, deepinfra.",
        ),
        "kittentts" => hook_unported(
            ctx,
            "kittentts (local ONNX TTS)",
            "Configure a supported TTS provider instead: edge, openai, elevenlabs, xai, gemini, minimax.",
        ),
        "piper" => hook_unported(
            ctx,
            "piper-tts (local neural TTS)",
            "Configure a supported TTS provider instead: edge, openai, elevenlabs, xai, gemini, minimax.",
        ),
        "ddgs" => hook_ddgs(ctx),
        other => Err(format!("unknown post-setup key: {other}")),
    }
}

fn install_satisfied(profile: &Path, key: &str, env: &dyn Fn(&str) -> Option<String>) -> bool {
    match key {
        // `_POST_SETUP_INSTALLED` in upstream registers only cua_driver.
        "cua_driver" => cua_driver_installed(profile, env),
        _ => true,
    }
}

/// First provider row post-setup key whose registered install predicate is unsatisfied.
/// Mirrors upstream `_pending_install_key` used by dashboard install-on-enable.
pub fn pending_install_key_with(
    profile: &Path,
    toolset: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    let category = category(toolset)?;
    for provider in category.providers {
        if let Some(key) = provider.post_setup
            && !install_satisfied(profile, key, env)
        {
            return Some(key);
        }
    }
    None
}

/// [`pending_install_key_with`] using the process environment.
pub fn pending_install_key(profile: &Path, toolset: &str) -> Option<&'static str> {
    pending_install_key_with(profile, toolset, &|name| std::env::var(name).ok())
}

/// Whether a provider row's config pairs currently match the profile's config file.
pub fn provider_active(profile: &Path, provider: &ProviderRow) -> bool {
    if provider.config.is_empty() {
        return false;
    }
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    let Ok(config) = hermes_config::document::parse_document(&source) else {
        return false;
    };
    provider.config.iter().all(|(path, expected)| {
        hermes_config::document::get_path(&config, path)
            .ok()
            .flatten()
            .and_then(|value| value.as_str())
            .is_some_and(|value| value.eq_ignore_ascii_case(expected))
    })
}

/// Whether a provider row's declared env vars are all present in the profile/environment.
pub fn provider_env_ready(
    profile: &Path,
    provider: &ProviderRow,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    provider
        .env
        .iter()
        .all(|prompt| read_env(profile, env, prompt.key).is_some())
}

/// Whether the profile names any explicit desktop driver setting (unused by hooks; kept for
/// parity with the computer-use config reader).
pub fn computer_use_settings(profile: &Path) -> ComputerUseSettings {
    let source = crate::profile_config::read_config(profile).unwrap_or_default();
    ComputerUseSettings::parse(&source).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn run(root: &Path, key: &str, env: &HashMap<String, String>) -> (PostSetupOutcome, String) {
        let mut output = Vec::new();
        let lookup = |name: &str| env.get(name).cloned();
        let mut ctx = PostSetupContext {
            profile: root,
            env: &lookup,
            out: &mut output,
        };
        let outcome = run_post_setup(&mut ctx, key).unwrap();
        (outcome, String::from_utf8(output).unwrap())
    }

    #[test]
    fn valid_keys_match_the_upstream_allowlist() {
        assert!(is_valid_post_setup_key("chromium"));
        assert!(is_valid_post_setup_key("cua_driver"));
        assert!(is_valid_post_setup_key("xai_grok"));
        assert!(is_valid_post_setup_key("openai_codex"));
        assert!(is_valid_post_setup_key("ddgs"));
        assert!(!is_valid_post_setup_key("not-a-hook"));
        for category in &CATEGORIES {
            for provider in category.providers {
                if let Some(key) = provider.post_setup {
                    assert!(is_valid_post_setup_key(key), "{key}");
                }
            }
        }
    }

    #[test]
    fn chromium_reports_configured_executable_and_hints_when_missing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (outcome, text) = run(root, "chromium", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::NeedsSetup);
        assert!(text.contains("Chromium is not installed"), "{text}");
        assert!(text.contains("hermes tools post-setup chromium"), "{text}");

        let browser = root.join("chromium-bin");
        std::fs::write(&browser, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&browser, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            root.join("config.yaml"),
            format!("browser:\n  executable_path: {}\n", browser.display()),
        )
        .unwrap();
        let (outcome, text) = run(root, "chromium", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("Chromium ready"), "{text}");
    }

    #[cfg(not(windows))]
    #[test]
    fn lightpanda_finds_binary_on_injected_path_and_hints_when_absent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profile");
        std::fs::create_dir_all(&root).unwrap();
        let (outcome, text) = run(&root, "lightpanda", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::NeedsSetup);
        assert!(text.contains("not found"), "{text}");
        assert!(text.contains(LIGHTPANDA_INSTALL_URL), "{text}");

        let bin_dir = temp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let binary = bin_dir.join("lightpanda");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&bin_dir]).unwrap();
        let env = env_map(&[("PATH", path.to_str().unwrap())]);
        let (outcome, text) = run(&root, "lightpanda", &env);
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("Lightpanda found"), "{text}");
        assert!(text.contains("lightpanda"), "{text}");
    }

    #[test]
    fn xai_grok_reads_auth_store_and_env() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (outcome, text) = run(root, "xai_grok", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::NeedsSetup);
        assert!(text.contains("hermes auth add xai-oauth"), "{text}");
        let (outcome, text) = run(root, "xai_grok", &env_map(&[("XAI_API_KEY", "test-key")]));
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("existing XAI_API_KEY"), "{text}");

        let state = serde_json::json!({
            "providers": {"xai-oauth": {"tokens": {"access_token": "token"}}}
        });
        std::fs::write(root.join("auth.json"), state.to_string()).unwrap();
        let (outcome, text) = run(root, "xai_grok", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("xAI Grok OAuth"), "{text}");
    }

    #[test]
    fn openai_codex_reads_auth_store() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (outcome, text) = run(root, "openai_codex", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::NeedsSetup);
        assert!(text.contains("hermes auth add openai-codex"), "{text}");
        let state = serde_json::json!({
            "providers": {"openai-codex": {"tokens": {"access_token": "token"}}}
        });
        std::fs::write(root.join("auth.json"), state.to_string()).unwrap();
        let (outcome, text) = run(root, "openai_codex", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("Codex/ChatGPT OAuth"), "{text}");
    }

    #[test]
    fn cua_driver_lookup_and_pending_install_key() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        assert!(!cua_driver_installed(root, &|_| None));
        assert_eq!(
            pending_install_key_with(root, "computer_use", &|_| None),
            Some("cua_driver")
        );
        assert_eq!(pending_install_key_with(root, "web", &|_| None), None);

        let binary = root.join("cua-driver-test-bin");
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = env_map(&[("HERMES_CUA_DRIVER_CMD", binary.to_str().unwrap())]);
        let lookup = |name: &str| env.get(name).cloned();
        assert!(cua_driver_installed(root, &lookup));
        assert_eq!(
            pending_install_key_with(root, "computer_use", &lookup),
            None
        );
        let (outcome, text) = run(root, "cua_driver", &env);
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("cua-driver found"), "{text}");
    }

    #[test]
    fn local_python_provider_hooks_are_honest_gaps() {
        let temp = tempfile::tempdir().unwrap();
        for key in ["faster_whisper", "kittentts", "piper"] {
            let (outcome, text) = run(temp.path(), key, &env_map(&[]));
            assert_eq!(outcome, PostSetupOutcome::Unavailable, "{key}");
            assert!(text.contains("not available in this port"), "{text}");
            assert!(text.contains("no download was attempted"), "{text}");
        }
        let (outcome, text) = run(temp.path(), "ddgs", &env_map(&[]));
        assert_eq!(outcome, PostSetupOutcome::Ready);
        assert!(text.contains("built in"), "{text}");
        let err = {
            let mut out = Vec::new();
            let mut ctx = PostSetupContext {
                profile: temp.path(),
                env: &|_| None,
                out: &mut out,
            };
            run_post_setup(&mut ctx, "missing").unwrap_err()
        };
        assert!(err.contains("unknown post-setup key"));
    }

    #[test]
    fn media_picker_rows_include_new_speech_providers() {
        let tts = category("tts").unwrap();
        assert!(
            tts.providers
                .iter()
                .any(|row| row.name == "Mistral (Voxtral TTS)")
        );
        assert!(tts.providers.iter().any(|row| row.name == "DeepInfra TTS"));
        let stt = category("stt").unwrap();
        assert!(stt.providers.iter().any(|row| row.name == "Local command"));
        let mistral = tts
            .providers
            .iter()
            .find(|row| row.name == "Mistral (Voxtral TTS)")
            .unwrap();
        assert_eq!(mistral.config, &[("tts.provider", "mistral")]);
        assert_eq!(mistral.env[0].key, "MISTRAL_API_KEY");
    }

    #[test]
    fn provider_catalog_covers_configured_toolsets() {
        for toolset in [
            "web",
            "image_gen",
            "video_gen",
            "tts",
            "stt",
            "x_search",
            "browser",
            "computer_use",
            "vision",
        ] {
            let category = category(toolset).unwrap_or_else(|| panic!("{toolset}"));
            assert!(!category.providers.is_empty(), "{toolset}");
        }
        assert!(category("memory").is_none());
        let web = category("web").unwrap();
        let firecrawl = web
            .providers
            .iter()
            .find(|row| row.name == "Firecrawl")
            .unwrap();
        assert_eq!(firecrawl.config, &[("web.backend", "firecrawl")]);
        assert_eq!(firecrawl.env[0].key, "FIRECRAWL_API_KEY");
        assert_eq!(firecrawl.post_setup, None);
    }
}
