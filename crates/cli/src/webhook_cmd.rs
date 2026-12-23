//! `hermes webhook` — manage dynamic webhook subscriptions stored in the profile home.
//!
//! Ports upstream `hermes_cli/webhook.py`: subscribe/update, list, remove and test routes in
//! `webhook_subscriptions.json` (0600, atomic), with the upstream name, delivery-target,
//! route-profile, cron-job-reference, signature and secret rules. The gateway-side webhook
//! receiver is not part of this command.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;

use anyhow::{Context, Result};
use hermes_config::document as doc;
use hermes_tools::profile_config::read_config;
use regex::Regex;
use serde_json::{Map, Value, json};

const SUBSCRIPTIONS_FILE: &str = "webhook_subscriptions.json";
const LOCK_FILE: &str = ".webhook_subscriptions.lock";

fn name_pattern() -> &'static Regex {
    static NAME: OnceLock<Regex> = OnceLock::new();
    NAME.get_or_init(|| {
        Regex::new(r"^[a-z0-9][a-z0-9_-]*$").expect("webhook name pattern is valid")
    })
}

fn subscriptions_path(root: &Path) -> std::path::PathBuf {
    root.join(SUBSCRIPTIONS_FILE)
}

/// The subscriptions file as an insertion-ordered map (Python dicts keep file order, which
/// `hermes webhook list` shows).
#[derive(Default)]
pub struct Subs(Vec<(String, Value)>);

impl Subs {
    fn get(&self, name: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }
    /// Python `d[name] = route`: an existing key keeps its position.
    fn insert(&mut self, name: String, route: Value) {
        match self.0.iter_mut().find(|(key, _)| *key == name) {
            Some(slot) => slot.1 = route,
            None => self.0.push((name, route)),
        }
    }
    fn remove(&mut self, name: &str) -> Option<Value> {
        let index = self.0.iter().position(|(key, _)| key == name)?;
        Some(self.0.remove(index).1)
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl IntoIterator for Subs {
    type Item = (String, Value);
    type IntoIter = std::vec::IntoIter<(String, Value)>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl serde::Serialize for Subs {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, route) in &self.0 {
            map.serialize_entry(name, route)?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for Subs {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Subs;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Subs, A::Error> {
                let mut subs = Subs::default();
                while let Some((key, value)) = map.next_entry::<String, Value>()? {
                    subs.insert(key, value);
                }
                Ok(subs)
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

fn load_subscriptions(root: &Path) -> Subs {
    let Ok(bytes) = fs::read(subscriptions_path(root)) else {
        return Subs::default();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    let mut subs: Subs = serde_json::from_str(text).unwrap_or_default();
    subs.0.retain(|(_, route)| route.is_object());
    subs
}

fn save_subscriptions(root: &Path, subscriptions: &Subs) -> Result<()> {
    let text = serde_json::to_string_pretty(subscriptions)? + "\n";
    let mut temporary = tempfile::NamedTempFile::new_in(root)?;
    std::io::Write::write_all(&mut temporary, text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary
        .persist(subscriptions_path(root))
        .context("write webhook subscriptions")?;
    Ok(())
}

fn webhook_config(root: &Path) -> Option<Value> {
    let source = read_config(root).ok()?;
    let config = doc::parse_document(&source).ok()?;
    doc::get_path(&config, "platforms.webhook")
        .ok()
        .flatten()
        .cloned()
}

fn setup_hint(root: &Path) -> String {
    format!(
        "\n  Webhook platform is not enabled. To set it up:\n\n  1. Run the gateway setup wizard:\n     hermes gateway setup\n\n  2. Or manually add to {}/config.yaml:\n     platforms:\n       webhook:\n         enabled: true\n         extra:\n           port: 8644\n           secret: \"your-global-hmac-secret\"\n\n  3. Or set environment variables in {}/.env:\n     WEBHOOK_ENABLED=true\n     WEBHOOK_PORT=8644\n     WEBHOOK_SECRET=your-global-secret\n\n  Then start the gateway: hermes gateway run\n",
        root.display(),
        root.display()
    )
}

fn enabled(root: &Path) -> bool {
    webhook_config(root)
        .and_then(|webhook| webhook.get("enabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn base_url(root: &Path) -> String {
    let extra = webhook_config(root)
        .and_then(|webhook| webhook.get("extra").cloned())
        .unwrap_or(Value::Null);
    let host = extra
        .get("host")
        .and_then(Value::as_str)
        .filter(|host| !host.is_empty() && *host != "0.0.0.0" && *host != "::")
        .unwrap_or("localhost");
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let port = extra.get("port").and_then(Value::as_u64).unwrap_or(8644);
    format!("http://{host}:{port}")
}

fn route_url(root: &Path, name: &str, route: &Value) -> String {
    let profile = route
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default");
    let prefix = if profile == "default" {
        String::new()
    } else {
        format!("/p/{profile}")
    };
    format!("{}{prefix}/webhooks/{name}", base_url(root))
}

/// Python `secrets.token_urlsafe(32)`: 32 random bytes, unpadded base64url.
fn generate_secret() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |acc, (i, byte)| {
            acc | (u32::from(*byte) << (16 - 8 * i))
        });
        let symbols = chunk.len() + 1;
        for i in 0..symbols {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn is_known_delivery_target(target: &str) -> bool {
    const BUILTIN: [&str; 17] = [
        "telegram",
        "discord",
        "slack",
        "signal",
        "sms",
        "whatsapp",
        "whatsapp_cloud",
        "matrix",
        "mattermost",
        "email",
        "bluebubbles",
        "qqbot",
        "api_server",
        "teams",
        "irc",
        "google_chat",
        "ntfy",
    ];
    // Platforms that left core for a catalog plugin (upstream `LEFT_CORE`).
    const LEFT_CORE: [&str; 8] = [
        "dingtalk",
        "feishu",
        "homeassistant",
        "qqbot",
        "wecom",
        "wecom_callback",
        "weixin",
        "yuanbao",
    ];
    matches!(target, "log" | "github_comment")
        || BUILTIN.contains(&target)
        || LEFT_CORE.contains(&target)
        || hermes_gateway::registry::PlatformRegistry::with_builtin().is_registered(target)
}

/// Python `[e.strip() for e in raw.split(",")] if raw else []` (empty entries are kept).
fn split_list(raw: &str) -> Vec<String> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .map(|entry| entry.trim().to_owned())
        .collect()
}

pub struct SubscribeArgs {
    pub name: String,
    pub prompt: String,
    pub events: String,
    pub description: String,
    pub skills: String,
    pub deliver: String,
    pub deliver_chat_id: String,
    pub secret: String,
    pub signature: Option<String>,
    pub route_profile: Option<String>,
    pub deliver_only: bool,
    pub mirror_to_session: bool,
    pub script: String,
    pub cron_job: String,
}

/// Upstream `normalize_profile_name` + `validate_profile_name` (`PROFILE_ID_RE`, reserved names).
fn validate_route_profile(raw: &str) -> std::result::Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("profile name cannot be empty".to_owned());
    }
    let name = if name.to_lowercase() == "default" {
        "default".to_owned()
    } else {
        name.to_lowercase()
    };
    if name == "default" {
        return Ok(name);
    }
    let bytes = name.as_bytes();
    if bytes.len() > 64
        || !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        || name.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return Err(format!(
            "'{name}' is not a valid profile name. Use up to 64 lowercase letters, numbers, hyphens or underscores, starting with a letter or number."
        ));
    }
    if matches!(name.as_str(), "hermes" | "test" | "tmp" | "root" | "sudo") {
        return Err(format!("Profile name '{name}' is reserved."));
    }
    Ok(name)
}

/// The profile directory a route runs in: the ambient profile for `default`.
fn route_profile_root(state_root: &Path, root: &Path, profile: &str) -> std::path::PathBuf {
    if profile == "default" {
        root.to_path_buf()
    } else {
        state_root.join("profiles").join(profile)
    }
}

/// Upstream `resolve_job_ref`: exact id first, then a case-insensitive name; ambiguous names fail.
fn resolve_cron_job(
    profile_root: &Path,
    reference: &str,
) -> std::result::Result<Option<String>, String> {
    let jobs = crate::cron_list::read_jobs(profile_root).map_err(|error| format!("{error:#}"))?;
    let field = |job: &Value, key: &str| {
        job.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    if let Some(job) = jobs.iter().find(|job| field(job, "id") == reference) {
        return Ok(Some(field(job, "id")));
    }
    let lower = reference.to_lowercase();
    let matches = jobs
        .iter()
        .filter(|job| field(job, "name").to_lowercase() == lower)
        .map(|job| field(job, "id"))
        .collect::<Vec<_>>();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        count => Err(format!(
            "Job name '{reference}' is ambiguous \u{2014} matches {count} jobs: {}. Use the job ID instead.",
            matches.join(", ")
        )),
    }
}

const REPAIR_FLAGS: [(&str, &str); 4] = [
    ("prompt", "--prompt"),
    ("description", "--description"),
    ("script", "--script"),
    ("cron_job", "--cron-job"),
];

fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "@%+=:,./-_".contains(ch))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\"'\"'"))
    }
}

/// A `subscribe` line that fixes the target and resupplies the route's other saved options.
fn repair_command(name: &str, route: &Value) -> String {
    let mut parts = vec![
        "hermes".to_owned(),
        "webhook".to_owned(),
        "subscribe".to_owned(),
        name.to_owned(),
        "--deliver".to_owned(),
        "telegram".to_owned(),
        "--deliver-chat-id".to_owned(),
        "<CHAT_ID>".to_owned(),
    ];
    for (key, flag) in REPAIR_FLAGS {
        if let Some(value) = route
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            parts.push(flag.to_owned());
            parts.push(shell_quote(value));
        }
    }
    for (key, flag) in [("events", "--events"), ("skills", "--skills")] {
        if let Some(items) = route
            .get(key)
            .and_then(Value::as_array)
            .filter(|v| !v.is_empty())
        {
            let joined = items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| item.to_string(), str::to_owned)
                })
                .collect::<Vec<_>>()
                .join(",");
            parts.push(flag.to_owned());
            parts.push(shell_quote(&joined));
        }
    }
    for (key, flag) in [
        ("deliver_only", "--deliver-only"),
        ("mirror_to_session", "--mirror-to-session"),
    ] {
        if route.get(key) == Some(&Value::Bool(true)) {
            parts.push(flag.to_owned());
        }
    }
    parts.join(" ")
}

pub fn subscribe(root: &Path, state_root: &Path, args: SubscribeArgs) -> Result<i32> {
    let SubscribeArgs {
        name,
        prompt,
        events: events_arg,
        description,
        skills,
        deliver,
        deliver_chat_id,
        secret: secret_arg,
        signature,
        route_profile,
        deliver_only,
        mirror_to_session,
        script,
        cron_job,
    } = args;
    if !enabled(root) {
        println!("{}", setup_hint(root));
        return Ok(1);
    }
    let _lock = hermes_config::file_lock::FileLock::acquire(&root.join(LOCK_FILE))?;
    let name = name.trim().to_lowercase().replace(' ', "-");
    let deliver = if deliver.is_empty() {
        "log".to_owned()
    } else {
        deliver
    };
    if !name_pattern().is_match(&name) {
        println!(
            "Error: Invalid name '{name}'. Use lowercase alphanumeric with hyphens/underscores."
        );
        return Ok(1);
    }
    if !is_known_delivery_target(&deliver) {
        println!(
            "Error: Unknown delivery target '{deliver}'. Use a platform name such as 'telegram'; pass its chat ID separately with --deliver-chat-id."
        );
        return Ok(1);
    }

    let mut subscriptions = load_subscriptions(root);
    let existing = subscriptions.get(&name).cloned();
    let is_update = existing.is_some();
    let existing = existing.unwrap_or(Value::Null);
    let existing_profile = existing
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let profile = match route_profile {
        None => existing_profile.clone(),
        Some(requested) => {
            let profile = match validate_route_profile(&requested) {
                Ok(profile) => profile,
                Err(error) => {
                    println!("Error: {error}");
                    return Ok(1);
                }
            };
            if profile != "default" && !state_root.join("profiles").join(&profile).is_dir() {
                println!("Error: Profile '{profile}' does not exist.");
                return Ok(1);
            }
            profile
        }
    };
    let profile_changed = is_update && profile != existing_profile;
    let existing_secret = existing.get("secret").and_then(Value::as_str).unwrap_or("");
    if profile_changed && !secret_arg.is_empty() && secret_arg == existing_secret {
        println!(
            "Error: Rebinding a webhook route requires a new HMAC secret. Omit --secret to generate one automatically, or provide a different secret."
        );
        return Ok(1);
    }
    let secret = if !secret_arg.is_empty() {
        secret_arg
    } else if !profile_changed && !existing_secret.is_empty() {
        existing_secret.to_owned()
    } else {
        generate_secret()
    };
    let events = split_list(&events_arg);
    let created_at = chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let mut route = Map::new();
    route.insert(
        "description".to_owned(),
        Value::String(if description.is_empty() {
            format!("Agent-created subscription: {name}")
        } else {
            description
        }),
    );
    route.insert(
        "events".to_owned(),
        Value::Array(events.iter().cloned().map(Value::String).collect()),
    );
    route.insert("secret".to_owned(), Value::String(secret.clone()));
    route.insert("prompt".to_owned(), Value::String(prompt.clone()));
    route.insert(
        "skills".to_owned(),
        Value::Array(split_list(&skills).into_iter().map(Value::String).collect()),
    );
    route.insert("deliver".to_owned(), Value::String(deliver.clone()));
    route.insert("profile".to_owned(), Value::String(profile.clone()));
    // New routes pin generic signatures; an update keeps the route's pin (even an invalid
    // `false`/`""`, which the gateway refuses rather than republishing it unpinned).
    match signature {
        Some(signature) => {
            route.insert("signature".to_owned(), Value::String(signature));
        }
        None if !is_update => {
            route.insert("signature".to_owned(), Value::String("generic".to_owned()));
        }
        None => {
            if let Some(kept) = existing.get("signature") {
                route.insert("signature".to_owned(), kept.clone());
            }
        }
    }
    route.insert("created_at".to_owned(), Value::String(created_at));

    if deliver_only {
        if !cron_job.is_empty() {
            println!(
                "Error: --deliver-only and --cron-job are mutually exclusive. --deliver-only pushes the rendered template as a message; --cron-job fires an existing cron job (which handles its own delivery)."
            );
            return Ok(1);
        }
        if deliver == "log" {
            println!(
                "Error: --deliver-only requires --deliver to be a real target (telegram, discord, slack, github_comment, etc.) \u{2014} not 'log'."
            );
            return Ok(1);
        }
        route.insert("deliver_only".to_owned(), Value::Bool(true));
    }
    if mirror_to_session {
        route.insert("mirror_to_session".to_owned(), Value::Bool(true));
    }
    let cron_job = cron_job.trim();
    if !cron_job.is_empty() {
        match resolve_cron_job(&route_profile_root(state_root, root, &profile), cron_job) {
            Err(error) => {
                println!("Error: {error}");
                return Ok(1);
            }
            Ok(None) => {
                println!(
                    "Error: no cron job matches '{cron_job}'. List jobs with: hermes cron list"
                );
                return Ok(1);
            }
            Ok(Some(id)) => {
                route.insert("cron_job".to_owned(), Value::String(id));
            }
        }
    }
    let script = script.trim();
    if !script.is_empty() {
        route.insert("script".to_owned(), Value::String(script.to_owned()));
    }
    if !deliver_chat_id.is_empty() {
        route.insert(
            "deliver_extra".to_owned(),
            json!({"chat_id": deliver_chat_id}),
        );
    }
    // A general update is not an enable operation: an explicit `enabled: false` survives.
    if existing.get("enabled") == Some(&Value::Bool(false)) {
        route.insert("enabled".to_owned(), Value::Bool(false));
    }
    let route = Value::Object(route);
    subscriptions.insert(name.clone(), route.clone());
    save_subscriptions(root, &subscriptions)?;

    println!(
        "\n  {} webhook subscription: {name}",
        if is_update { "Updated" } else { "Created" }
    );
    println!("  URL:    {}", route_url(root, &name, &route));
    println!("  Profile: {profile}");
    println!(
        "  Secret: {} (full value in {}/{SUBSCRIPTIONS_FILE})",
        doc::mask_secret(&secret),
        root.display()
    );
    println!(
        "  Events: {}",
        if events.is_empty() {
            "(all)".to_owned()
        } else {
            events.join(", ")
        }
    );
    println!(
        "  Signature: {}",
        match route.get("signature") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => python_str(other),
            None => "any supported scheme (unpinned)".to_owned(),
        }
    );
    println!("  Deliver: {deliver}");
    if route.get("deliver_only").is_some() {
        println!("  Mode: direct delivery (no agent, zero LLM cost)");
    }
    if route.get("mirror_to_session").is_some() {
        println!("  Replies: each delivery is mirrored into the target chat's session");
    }
    if let Some(job) = route.get("cron_job").and_then(Value::as_str) {
        println!("  Mode: cron-job trigger \u{2014} fires job '{job}' on each event");
    }
    if !prompt.is_empty() {
        let preview = prompt.chars().take(80).collect::<String>();
        let suffix = if prompt.chars().count() > 80 {
            "..."
        } else {
            ""
        };
        println!(
            "  {}: {preview}{suffix}",
            if route.get("deliver_only").is_some() {
                "Message"
            } else {
                "Prompt"
            }
        );
    }
    if let Some(script) = route.get("script").and_then(Value::as_str) {
        println!("  Script: {script}");
    }
    println!("\n  Configure your service to POST to the URL above.");
    println!("  Use the route's stored secret for HMAC-SHA256 signature validation.");
    println!("  The gateway must be running to receive events (hermes gateway run).\n");
    Ok(0)
}

/// Python `str()` of a JSON scalar (used for a hand-edited, non-string `signature`).
fn python_str(value: &Value) -> String {
    match value {
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

pub fn list(root: &Path) -> Result<i32> {
    if !enabled(root) {
        println!("{}", setup_hint(root));
        return Ok(1);
    }
    let subscriptions = load_subscriptions(root);
    if subscriptions.is_empty() {
        println!("  No dynamic webhook subscriptions.");
        println!("  Create one with: hermes webhook subscribe <name>");
        return Ok(0);
    }
    println!("\n  {} webhook subscription(s):\n", subscriptions.len());
    for (name, route) in subscriptions {
        let events = route
            .get("events")
            .and_then(Value::as_array)
            .map(|events| {
                events
                    .iter()
                    .map(|event| {
                        event
                            .as_str()
                            .map_or_else(|| event.to_string(), str::to_owned)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|events| !events.is_empty())
            .unwrap_or_else(|| "(all)".to_owned());
        let deliver_target = route.get("deliver").and_then(Value::as_str);
        let mut deliver = deliver_target.unwrap_or("log").to_owned();
        let invalid_delivery = deliver_target
            .is_none_or(|target| !is_known_delivery_target(target))
            && route.get("deliver").is_some();
        if invalid_delivery {
            deliver = format!("{deliver} (INVALID)");
        }
        if route
            .get("deliver_only")
            .is_some_and(|v| !matches!(v, Value::Bool(false) | Value::Null))
        {
            deliver = format!("{deliver} (direct \u{2014} no agent)");
        }
        if let Some(job) = route
            .get("cron_job")
            .and_then(Value::as_str)
            .filter(|j| !j.is_empty())
        {
            deliver = format!("cron job '{job}'");
        }
        let description = route
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let profile = route
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or("default");
        println!("  \u{25c6} {name}");
        if !description.is_empty() {
            println!("    {description}");
        }
        println!("    URL:     {}", route_url(root, &name, &route));
        println!("    Profile: {profile}");
        println!("    Events:  {events}");
        println!("    Deliver: {deliver}");
        if invalid_delivery {
            println!("    Fix:     {}", repair_command(&name, &route));
            println!(
                "             (subscribe replaces the whole route; adjust the platform and chat ID as needed)"
            );
        }
        if let Some(script) = route
            .get("script")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            println!("    Script:  {script}");
        }
        println!();
    }
    Ok(0)
}

pub fn remove(root: &Path, name: &str) -> Result<i32> {
    if !enabled(root) {
        println!("{}", setup_hint(root));
        return Ok(1);
    }
    let _lock = hermes_config::file_lock::FileLock::acquire(&root.join(LOCK_FILE))?;
    let name = name.trim().to_lowercase();
    let mut subscriptions = load_subscriptions(root);
    if subscriptions.remove(&name).is_none() {
        // Upstream prints and returns normally: the exit status stays 0.
        println!("  No subscription named '{name}'.");
        println!("  Note: Static routes from config.yaml cannot be removed here.");
        return Ok(0);
    }
    save_subscriptions(root, &subscriptions)?;
    println!("  Removed webhook subscription: {name}");
    Ok(0)
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner);
    outer
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Sign like the route's pinned provider would; generic and unpinned routes get timestamp-bound V2.
fn test_signature_headers(
    scheme: Option<&str>,
    secret: &str,
    body: &[u8],
) -> Vec<(&'static str, String)> {
    let body_mac = hmac_sha256_hex(secret.as_bytes(), body);
    match scheme {
        Some("github") => vec![
            ("X-Hub-Signature-256", format!("sha256={body_mac}")),
            ("X-GitHub-Event", "test".to_owned()),
        ],
        Some("linear") => vec![("Linear-Signature", body_mac)],
        Some("gitlab") => vec![
            ("X-Gitlab-Token", secret.to_owned()),
            ("X-Gitlab-Event", "test".to_owned()),
        ],
        _ => {
            let timestamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs())
                .to_string();
            let mut signed = timestamp.clone().into_bytes();
            signed.push(b'.');
            signed.extend_from_slice(body);
            vec![
                (
                    "X-Webhook-Signature-V2",
                    hmac_sha256_hex(secret.as_bytes(), &signed),
                ),
                ("X-Webhook-Timestamp", timestamp),
            ]
        }
    }
}

/// Send a test POST to a webhook route.
pub async fn test(root: &Path, name: &str, payload: &str) -> Result<i32> {
    if !enabled(root) {
        println!("{}", setup_hint(root));
        return Ok(1);
    }
    let name = name.trim().to_lowercase();
    let subscriptions = load_subscriptions(root);
    let Some(route) = subscriptions.get(&name) else {
        println!("  No subscription named '{name}'.");
        return Ok(0);
    };
    let secret = route.get("secret").and_then(Value::as_str).unwrap_or("");
    let url = route_url(root, &name, route);
    let payload = if payload.is_empty() {
        r#"{"test": true, "event_type": "test", "message": "Hello from hermes webhook test"}"#
    } else {
        payload
    };
    let scheme = route.get("signature").and_then(Value::as_str);
    println!("  Sending test POST to {url}");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let mut request = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(payload.to_owned());
    for (header, value) in test_signature_headers(scheme, secret, payload.as_bytes()) {
        request = request.header(header, value);
    }
    match request.send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            let body = response.text().await.unwrap_or_default();
            println!("  Response ({status}): {body}");
        }
        Err(error) => {
            println!("  Error: {error}");
            println!("  Is the gateway running? (hermes gateway run)");
        }
    }
    Ok(0)
}
