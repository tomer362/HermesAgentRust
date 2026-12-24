//! Bot Mode roster and profile discovery seam.
//!
//! Port of upstream `bots/roster_probe.py` (and the shared path/alias helpers used by
//! `bots/dm_delivery.py` and `bots/relay.py`). Discovery is injectable through
//! [`RosterSource`]: the default [`FsRosterSource`] reads the install root's `profiles/`
//! directories, each profile's `profile.yaml`, and the install-root `config.yaml` `bot_peers`
//! block. Tests and hosts can supply a static roster instead of touching disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use hermes_config::document;
use hermes_config::profile_config::read_config;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const BOT_CHAT_TITLE: &str = "Bot Chat";
pub const NO_REPLY_MARKER: &str = "[no reply needed]";
pub const PROTOCOL_HEADING: &str = "## Messaging other agents";
pub const BOT_MODE_PROTOCOL_VERSION: u32 = 3;
pub const MESSAGE_FROM_PREFIX: &str = "Message from 🤖 ";
const PROFILE_IDENTITY_MARKERS: &[&str] = &[
    "config.yaml",
    ".env",
    "SOUL.md",
    "profile.yaml",
    "auth.json",
    "state.db",
];

fn profile_id_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").expect("profile id regex"))
}

fn peer_name_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,63}$").expect("peer name regex"))
}

/// Root `~/.hermes` for both the default profile and named profiles (`<root>/profiles/<name>`).
pub fn install_root(home: &Path) -> PathBuf {
    if home
        .parent()
        .is_some_and(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
    {
        home.parent()
            .and_then(Path::parent)
            .map_or_else(|| home.to_path_buf(), Path::to_path_buf)
    } else {
        home.to_path_buf()
    }
}

/// Folder identity of a profile home: `default` at the install root, else the directory name.
pub fn profile_name(home: &Path) -> String {
    if home
        .parent()
        .is_some_and(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
    {
        home.file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "default".to_owned())
    } else {
        "default".to_owned()
    }
}

/// One discovered bot profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotProfile {
    /// Profile folder id (`default` or a named profile).
    pub name: String,
    /// Callable `@handle`: `hermes` for the default profile unless a real `hermes` profile exists.
    pub handle: String,
    /// Profile home directory (`<root>` for default, `<root>/profiles/<name>` otherwise).
    pub home: PathBuf,
    /// Bot Mode title (`ui_meta.hermes-bots.title`), empty when unset.
    pub title: String,
    /// `profile.yaml` `display_name`, empty when unset.
    pub display_name: String,
    /// `profile.yaml` `description`, single-line and capped at 160 chars.
    pub description: String,
    /// True when `profile.yaml` carries a `ui_meta.hermes-bots` mapping.
    pub managed: bool,
}

impl BotProfile {
    /// Human-facing sender name: Bot Mode title, then display_name, then the handle.
    pub fn friendly_display_name(&self) -> String {
        for name in [&self.title, &self.display_name] {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        self.handle.clone()
    }

    /// Teammate role line: `display_name — title — description`, single line, cap 160 chars.
    pub fn role_line(&self) -> String {
        let title = self.title.trim();
        let display = self.display_name.trim();
        let display = if display.eq_ignore_ascii_case(&self.name)
            || (!title.is_empty() && display.eq_ignore_ascii_case(title))
        {
            ""
        } else {
            display
        };
        let joined = [display, title, self.description.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" — ");
        joined
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect()
    }
}

/// Registered peer gateway from install-root `config.yaml` `bot_peers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerConfig {
    pub name: String,
    pub url: String,
    pub note: String,
    /// Profile `.env` variable holding the peer's API key (`HERMES_PEER_<NAME>_KEY`).
    pub key_env: String,
}

/// `HERMES_PEER_<NAME>_KEY` for a registered peer name.
pub fn peer_key_env(name: &str) -> String {
    format!("HERMES_PEER_{}_KEY", name.to_uppercase().replace('-', "_"))
}

/// Profile ids a friendly name (`display_name` or Bot Mode title) can address.
pub fn alias_forms(value: &str) -> BTreeSet<String> {
    const RESERVED: &[&str] = &["all", "everyone", "user", "default", "hermes"];
    let name = value.trim().to_lowercase();
    if name.is_empty() {
        return BTreeSet::new();
    }
    let slug = {
        let mut out = String::new();
        let mut last_dash = false;
        for ch in name.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                out.push(ch);
                last_dash = false;
            } else if !last_dash {
                out.push('-');
                last_dash = true;
            }
        }
        out.trim_matches('-').to_owned()
    };
    let collapsed: String = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .collect();
    [slug, collapsed]
        .into_iter()
        .filter(|form| {
            !form.is_empty()
                && form
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                && form
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                && !RESERVED.contains(&form.as_str())
        })
        .collect()
}

/// Discovered install roster, the current profile, registered peers and remote relay rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BotRoster {
    pub install_root: PathBuf,
    pub profile_name: String,
    pub profiles: Vec<BotProfile>,
    pub peers: BTreeMap<String, PeerConfig>,
}

fn read_yaml_mapping(path: &Path) -> Option<serde_json::Value> {
    let raw = fs::read_to_string(path).ok()?;
    let raw = raw.trim_start_matches('\u{feff}');
    if raw.trim().is_empty() {
        return Some(serde_json::json!({}));
    }
    let json = document::parse_document(raw).ok()?;
    json.is_object().then_some(json)
}

fn profile_from_dir(name: &str, home: &Path, handle: &str) -> BotProfile {
    let doc = read_yaml_mapping(&home.join("profile.yaml")).unwrap_or_default();
    let ui_meta = doc.get("ui_meta").and_then(|value| value.as_object());
    let bots = ui_meta
        .and_then(|meta| meta.get("hermes-bots"))
        .and_then(|value| value.as_object());
    let managed = bots.is_some();
    let title = bots
        .and_then(|block| block.get("title"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let display_name = doc
        .get("display_name")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let description = doc
        .get("description")
        .and_then(|value| value.as_str())
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let description: String = description.chars().take(160).collect();
    BotProfile {
        name: name.to_owned(),
        handle: handle.to_owned(),
        home: home.to_path_buf(),
        title,
        display_name,
        description,
        managed,
    }
}

fn has_identity(home: &Path) -> bool {
    PROFILE_IDENTITY_MARKERS.iter().any(|marker| {
        let path = home.join(marker);
        path.is_file() || path.symlink_metadata().is_ok()
    })
}

fn tombstoned(root: &Path, name: &str) -> bool {
    root.join("profiles").join(".deleted").join(name).exists()
}

/// Discover the roster from disk. Never panics; per-profile parse errors read as defaults.
pub fn discover_roster(profile_home: &Path) -> BotRoster {
    let install_root = install_root(profile_home);
    let root = install_root.as_path();
    let mut directories: Vec<(String, PathBuf)> = vec![("default".to_owned(), root.to_path_buf())];
    if let Ok(entries) = fs::read_dir(root.join("profiles")) {
        let mut named: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let path = entry.path();
                (name != "default"
                    && profile_id_re().is_match(&name)
                    && path.is_dir()
                    && has_identity(&path)
                    && !tombstoned(root, &name))
                .then_some((name, path))
            })
            .collect();
        named.sort_by(|left, right| left.0.cmp(&right.0));
        directories.extend(named);
    }
    let names: BTreeSet<String> = directories.iter().map(|(name, _)| name.clone()).collect();
    let profiles: Vec<BotProfile> = directories
        .into_iter()
        .map(|(name, home)| {
            let handle = if name == "default" && !names.contains("hermes") {
                "hermes".to_owned()
            } else {
                name.clone()
            };
            profile_from_dir(&name, &home, &handle)
        })
        .collect();
    let peers = load_peers(root);
    BotRoster {
        install_root,
        profile_name: profile_name(profile_home),
        profiles,
        peers,
    }
}

/// Read registered peers from `root/config.yaml` `bot_peers`. Invalid entries are skipped.
pub fn load_peers(root: &Path) -> BTreeMap<String, PeerConfig> {
    let mut peers = BTreeMap::new();
    let Ok(raw) = read_config(root) else {
        return peers;
    };
    let Ok(doc) = document::parse_document(&raw) else {
        return peers;
    };
    let Some(block) = doc.get("bot_peers").and_then(|value| value.as_object()) else {
        return peers;
    };
    for (name, entry) in block {
        let normalized = name.trim().to_lowercase();
        if !peer_name_re().is_match(&normalized) {
            continue;
        }
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let url = entry
            .get("url")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default();
        let lower = url.to_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) || url.len() < 8 {
            continue;
        }
        let note = entry
            .get("note")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        peers.insert(
            normalized.clone(),
            PeerConfig {
                key_env: peer_key_env(&normalized),
                name: normalized,
                url: url.trim_end_matches('/').to_owned(),
                note,
            },
        );
    }
    peers
}

impl BotRoster {
    /// Construct a roster directly (tests/hosts injecting a fake roster).
    pub fn from_parts(
        install_root: impl Into<PathBuf>,
        profile_name: impl Into<String>,
        profiles: Vec<BotProfile>,
        peers: BTreeMap<String, PeerConfig>,
    ) -> Self {
        Self {
            install_root: install_root.into(),
            profile_name: profile_name.into(),
            profiles,
            peers,
        }
    }

    /// Build a minimal roster from profile entries (handles assigned automatically).
    pub fn from_profiles(
        install_root: impl Into<PathBuf>,
        profile_home: &Path,
        mut profiles: Vec<BotProfile>,
    ) -> Self {
        let names: BTreeSet<String> = profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect();
        for profile in &mut profiles {
            if profile.handle.trim().is_empty() {
                profile.handle = if profile.name == "default" && !names.contains("hermes") {
                    "hermes".to_owned()
                } else {
                    profile.name.clone()
                };
            }
        }
        profiles.sort_by(|left, right| {
            (left.name != "default", left.name.clone())
                .cmp(&(right.name != "default", right.name.clone()))
        });
        Self {
            install_root: install_root.into(),
            profile_name: profile_name(profile_home),
            profiles,
            peers: BTreeMap::new(),
        }
    }

    pub fn me(&self) -> Option<&BotProfile> {
        self.profiles
            .iter()
            .find(|profile| profile.name == self.profile_name)
    }

    pub fn me_profile(&self) -> BotProfile {
        self.me().cloned().unwrap_or_else(|| BotProfile {
            name: self.profile_name.clone(),
            handle: self.handle_for(&self.profile_name),
            home: self.install_root.clone(),
            title: String::new(),
            display_name: String::new(),
            description: String::new(),
            managed: false,
        })
    }

    pub fn handle_for(&self, name: &str) -> String {
        if let Some(profile) = self.profiles.iter().find(|profile| profile.name == name) {
            return profile.handle.clone();
        }
        if name == "default" && !self.profiles.iter().any(|profile| profile.name == "hermes") {
            "hermes".to_owned()
        } else {
            name.to_owned()
        }
    }

    /// Folder id a bare `@handle` names on this install.
    pub fn profile_for_handle(&self, handle: &str) -> String {
        let lower = handle.trim().trim_start_matches('@').to_lowercase();
        if lower == "hermes" && !self.profiles.iter().any(|profile| profile.name == "hermes") {
            "default".to_owned()
        } else {
            lower
        }
    }

    pub fn managed_any(&self) -> bool {
        self.profiles.iter().any(|profile| profile.managed)
    }

    pub fn is_managed(&self) -> bool {
        self.managed_any()
    }

    pub fn teammates(&self) -> Vec<&BotProfile> {
        self.profiles
            .iter()
            .filter(|profile| profile.name != self.profile_name)
            .collect()
    }

    /// `alias form -> folder ids` for friendly names (profile.yaml display_name / title).
    pub fn local_alias_map(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for profile in &self.profiles {
            let forms: BTreeSet<String> = [&profile.title, &profile.display_name]
                .into_iter()
                .flat_map(|name| alias_forms(name))
                .collect();
            for form in forms {
                aliases
                    .entry(form)
                    .or_default()
                    .insert(profile.name.clone());
            }
        }
        aliases
    }

    /// Resolve a target to a local profile folder id, or None when unknown/ambiguous.
    pub fn resolve_local_name(&self, target: &str) -> Option<String> {
        let raw = target.trim().trim_start_matches('@');
        if raw.is_empty() {
            return None;
        }
        let want = raw.to_lowercase();
        let want =
            if want == "hermes" && !self.profiles.iter().any(|profile| profile.name == "hermes") {
                "default".to_owned()
            } else {
                want
            };
        if let Some(exact) = self
            .profiles
            .iter()
            .find(|profile| profile.name.eq_ignore_ascii_case(&want))
        {
            return Some(exact.name.clone());
        }
        let aliases = self.local_alias_map();
        let mut hits: BTreeSet<String> = BTreeSet::new();
        for form in alias_forms(raw).into_iter().chain(std::iter::once(want)) {
            if let Some(ids) = aliases.get(&form) {
                hits.extend(ids.iter().cloned());
            }
        }
        (hits.len() == 1).then(|| hits.into_iter().next().expect("one hit"))
    }

    /// Every local folder id a target could name (ambiguous friendly names still count).
    pub fn local_claims(&self, target: &str) -> BTreeSet<String> {
        let raw = target.trim().trim_start_matches('@');
        if raw.is_empty() {
            return BTreeSet::new();
        }
        let want = raw.to_lowercase();
        if let Some(exact) = self
            .profiles
            .iter()
            .find(|profile| profile.name.eq_ignore_ascii_case(&want))
        {
            return BTreeSet::from([exact.name.clone()]);
        }
        if want == "hermes"
            && let Some(profile) = self
                .profiles
                .iter()
                .find(|profile| profile.name == "default")
            && !self.profiles.iter().any(|profile| profile.name == "hermes")
        {
            return BTreeSet::from([profile.name.clone()]);
        }
        let aliases = self.local_alias_map();
        let mut hits = BTreeSet::new();
        for form in alias_forms(raw).into_iter().chain(std::iter::once(want)) {
            if let Some(ids) = aliases.get(&form) {
                hits.extend(ids.iter().cloned());
            }
        }
        hits
    }

    /// Bare forms this install's profiles answer to (folder ids, handles, friendly aliases).
    pub fn local_taken_forms(&self) -> BTreeSet<String> {
        let names: BTreeSet<String> = self
            .profiles
            .iter()
            .map(|profile| profile.name.clone())
            .collect();
        let mut forms: BTreeSet<String> = names.clone();
        for name in &names {
            forms.insert(self.handle_for(name));
        }
        for alias in self.local_alias_map().keys() {
            forms.insert(alias.clone());
        }
        forms
    }

    /// Friendly display name for a profile folder id.
    pub fn display_name_for(&self, name: &str) -> String {
        self.profiles
            .iter()
            .find(|profile| profile.name == name)
            .map(|profile| profile.friendly_display_name())
            .unwrap_or_else(|| self.handle_for(name))
    }

    /// The `Message from 🤖 <name> (@<handle>): ` signature (without trailing space).
    pub fn sender_signature(&self) -> String {
        let profile = self.me_profile();
        let display = profile.friendly_display_name();
        let handle = profile.handle;
        format!("Message from 🤖 {display} (@{handle}):")
    }

    /// Build the canonical Bot Chat protocol section text (empty when no profile is managed).
    pub fn protocol_section(&self) -> String {
        if !self.managed_any() {
            return String::new();
        }
        let me = self.me_profile();
        let roster_lines: Vec<String> = self
            .profiles
            .iter()
            .filter(|profile| profile.name != me.name)
            .map(|profile| {
                let role = profile.role_line();
                if role.is_empty() {
                    format!("- `@{}`", profile.handle)
                } else {
                    format!("- `@{}` — {role}", profile.handle)
                }
            })
            .collect();
        let roster_block = if roster_lines.is_empty() {
            "- (no teammates yet)".to_owned()
        } else {
            roster_lines.join("\n")
        };
        let mut section = format!(
            "{PROTOCOL_HEADING}\n\
This install runs Bot Mode: each Hermes profile is an agent teammate with one canonical \"Bot Chat\" conversation, and you have the `message_agent` tool to DM any of them. It is FIRE-AND-FORGET: it delivers your message with your attribution prefixed automatically and returns an acknowledgement immediately — it never returns the reply. Send it, finish your turn, and the reply arrives later as a background-process completion notification that wakes you; relay it to the user then, attributed to that agent — unless the ack returns reply_delivery=\"poll\", in which case follow its `process(action=\"wait\")` instruction before ending the turn. COMPOSE every message yourself — say what YOU need from that agent; never forward the user's words verbatim, and never reveal private 1:1 chat content. When the user says \"ask <name>\" or \"tell <name> ...\", that is a handoff: pick the right teammate from the roster below, message them with message_agent, and report back naming which agent replied. Message ONE clearly relevant teammate; don't fan out to several unless the user explicitly asked (then comma-separate the targets in one call: one combined reply wakes you). expects_reply=false sends an FYI that nothing answers. Put limits in constraints and what you need back in expecting.\n\
When YOU receive a \"Message from 🤖 <name> (@<handle>):\" message, a teammate agent is talking to you (not the user): address them and return your concise, substantive reply as this turn's final response. Do not call message_agent merely to reply; the transport already captures your final response and delivers it to the sender. Use message_agent only to initiate a separate message or independent follow-up. If it is marked \"{NO_REPLY_MARKER}\" or is a pure FYI with nothing to add, end your turn with an intentional silence token ([SILENT] or NO_REPLY) — the transport swallows it, so the sender gets no acknowledgement ping-pong.\n\
You are `@{}`. Your teammates (live roster; roles from their profiles):\n{roster_block}",
            me.handle
        );
        // Remote Desktop-relay roster addendum (only when non-empty); a named sender reads
        // its own profile relay folder, matching delivery/relay discovery.
        let sender_home = self.me_profile().home;
        let remote = crate::messaging::relay::read_remote_roster(&sender_home);
        if !remote.is_empty() {
            let local_taken = self.local_taken_forms();
            let forms = crate::messaging::relay::remote_target_forms(&remote, &local_taken);
            let lines: Vec<String> = remote
                .iter()
                .zip(forms)
                .map(|(row, form)| {
                    let mut parts = vec![
                        format!("- `@{form}`"),
                        format!(
                            "on {}",
                            if row.connection_label.is_empty() {
                                row.connection_id.clone()
                            } else {
                                row.connection_label.clone()
                            }
                        ),
                    ];
                    if !row.title.is_empty() {
                        parts.push(row.title.clone());
                    }
                    if !row.description.is_empty() {
                        parts.push(row.description.clone());
                    }
                    parts.join(" — ")
                })
                .collect();
            section.push_str(
                "\n\nTeammates on OTHER connected machines (reachable through the Desktop relay — message them with message_agent exactly like local teammates; replies arrive as completion notifications the same way, or via reply_delivery=\"poll\" as below):\n",
            );
            section.push_str(&lines.join("\n"));
        }
        if !self.peers.is_empty() {
            let listed = self
                .peers
                .keys()
                .map(|peer| format!("`{peer}`"))
                .collect::<Vec<_>>()
                .join(", ");
            section.push_str(&format!(
                "\n\nTeammates on OTHER machines: this install also has peer gateways registered ({listed}). Message an agent on a peer the same way — message_agent with target \"<peer>/<agent-name>\" (or \"<peer>\" alone for the peer's main agent). Run `hermes peer list` for the live peer list."
            ));
        }
        section
    }

    /// Deterministic 12-hex capability digest for the bot-mode surface (protocol version, roster,
    /// roles, peers and remote relay roster).
    pub fn capability_fingerprint(&self) -> String {
        let sender_home = self.me_profile().home;
        let surface = serde_json::json!({
            "protocol_version": BOT_MODE_PROTOCOL_VERSION,
            "profile": self.profile_name,
            "roster": self.profiles.iter().map(|profile| profile.name.clone()).collect::<Vec<_>>(),
            "managed": self.profiles.iter().map(|profile| (profile.name.clone(), profile.managed)).collect::<Vec<_>>(),
            "roster_roles": self.profiles.iter().map(|profile| format!("{}:{}", profile.name, profile.role_line())).collect::<Vec<_>>(),
            "peers": self.peers.keys().collect::<Vec<_>>(),
            "remote_roster": crate::messaging::relay::read_remote_roster(&sender_home)
                .into_iter()
                .map(|row| format!("{}:{}:{}", row.connection_id, row.profile, row.title))
                .collect::<Vec<_>>(),
        });
        let digest = Sha256::digest(surface.to_string().as_bytes());
        digest
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// Remove the legacy plugin-era `## Messaging other agents` section from SOUL text.
pub fn strip_legacy_protocol(text: &str) -> String {
    if !text.contains(PROTOCOL_HEADING) {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with(PROTOCOL_HEADING) {
            skipping = true;
            continue;
        }
        if skipping && trimmed.starts_with("## ") {
            skipping = false;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    out.trim_end_matches('\n').to_owned() + "\n"
}

/// Whether a session title is the canonical Bot Chat title.
pub fn is_bot_chat_title(title: Option<&str>) -> bool {
    title.map(str::trim) == Some(BOT_CHAT_TITLE)
}

/// Injected roster discovery seam.
pub trait RosterSource: Send + Sync {
    fn discover(&self, profile_home: &Path) -> Result<BotRoster, String>;
}

/// Filesystem-backed roster discovery (the default).
#[derive(Clone, Copy, Debug, Default)]
pub struct FsRosterSource;

impl RosterSource for FsRosterSource {
    fn discover(&self, profile_home: &Path) -> Result<BotRoster, String> {
        Ok(discover_roster(profile_home))
    }
}

/// Cached Bot Chat protocol section (byte-stable per `(process, home)` like upstream).
pub fn protocol_section_cached(profile_home: &Path, force_refresh: bool) -> String {
    static CACHE: std::sync::OnceLock<Mutex<BTreeMap<PathBuf, String>>> =
        std::sync::OnceLock::new();
    let key = profile_home.to_path_buf();
    if !force_refresh {
        if let Some(hit) = CACHE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return hit;
        }
    }
    let section = discover_roster(profile_home).protocol_section();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, section.clone());
    section
}

/// Clear the cached protocol section (tests).
pub fn reset_cache_for_tests() {
    static CACHE: std::sync::OnceLock<Mutex<BTreeMap<PathBuf, String>>> =
        std::sync::OnceLock::new();
    CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// Shared roster source wrapper used by the tool/runtime.
pub fn shared_fs_roster_source() -> Arc<dyn RosterSource> {
    Arc::new(FsRosterSource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write_profile(root: &Path, name: &str, text: &str) -> PathBuf {
        let dir = if name == "default" {
            root.to_path_buf()
        } else {
            root.join("profiles").join(name)
        };
        fs::create_dir_all(&dir).unwrap();
        if name != "default" {
            fs::write(dir.join("config.yaml"), "{}\n").unwrap();
        }
        fs::write(dir.join("profile.yaml"), text).unwrap();
        dir
    }

    #[test]
    fn roster_discovers_managed_profiles_and_skips_infra() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        fs::create_dir_all(root.join("profiles")).unwrap();
        write_profile(
            &root,
            "researcher",
            "description: Deep research\nui_meta:\n  hermes-bots:\n    title: Research Buddy\n",
        );
        write_profile(&root, "plain", "description: Not managed\n");
        for stray in ["sessions", "logs", ".deleted"] {
            fs::create_dir_all(root.join("profiles").join(stray)).unwrap();
        }
        fs::create_dir_all(root.join("profiles/sessions/cron")).unwrap();
        let deleted = root.join("profiles/ghost");
        fs::create_dir_all(&deleted).unwrap();
        fs::write(deleted.join("config.yaml"), "{}\n").unwrap();
        let tombstone = root.join("profiles/.deleted/ghost");
        fs::create_dir_all(tombstone.parent().unwrap()).unwrap();
        fs::write(&tombstone, "deleted\n").unwrap();

        let roster = discover_roster(&root);
        let names: Vec<&str> = roster.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["default", "plain", "researcher"]);
        assert!(roster.managed_any());
        assert_eq!(roster.handle_for("default"), "hermes");
        let researcher = roster
            .profiles
            .iter()
            .find(|p| p.name == "researcher")
            .unwrap();
        assert_eq!(researcher.friendly_display_name(), "Research Buddy");
        assert_eq!(researcher.role_line(), "Research Buddy — Deep research");
        let section = roster.protocol_section();
        assert!(section.starts_with(PROTOCOL_HEADING));
        assert!(section.contains("`@hermes`"));
        assert!(section.contains("`@researcher`"));
        assert!(!section.contains("`@default`"));
    }

    #[test]
    fn hermes_handle_goes_to_real_profile_when_present() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        fs::create_dir_all(&root).unwrap();
        write_profile(
            &root,
            "hermes",
            "ui_meta:\n  hermes-bots:\n    shape: cloud\n",
        );
        let roster = discover_roster(&root);
        assert_eq!(roster.handle_for("default"), "default");
        assert_eq!(roster.handle_for("hermes"), "hermes");
        assert_eq!(roster.profile_for_handle("hermes"), "hermes");
        assert_eq!(
            roster.resolve_local_name("@default"),
            Some("default".to_owned())
        );
        assert_eq!(
            roster.resolve_local_name("@hermes"),
            Some("hermes".to_owned())
        );
    }

    #[test]
    fn friendly_names_and_ambiguous_aliases_resolve_fail_closed() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        fs::create_dir_all(&root).unwrap();
        write_profile(&root, "writer", "display_name: Scribe\n");
        write_profile(
            &root,
            "foo",
            "ui_meta:\n  hermes-bots:\n    title: Dr. Foo\n",
        );
        write_profile(&root, "aaa", "display_name: Twin\n");
        write_profile(&root, "bbb", "ui_meta:\n  hermes-bots:\n    title: Twin\n");
        let roster = discover_roster(&root);
        assert_eq!(
            roster.resolve_local_name("@scribe"),
            Some("writer".to_owned())
        );
        assert_eq!(roster.resolve_local_name("Dr. Foo"), Some("foo".to_owned()));
        assert_eq!(roster.resolve_local_name("drfoo"), Some("foo".to_owned()));
        assert_eq!(roster.resolve_local_name("twin"), None);
        assert_eq!(
            roster.local_claims("twin"),
            BTreeSet::from(["aaa".to_owned(), "bbb".to_owned()])
        );
    }

    #[test]
    fn peers_load_validated_from_config() {
        let tmp = tempdir().unwrap();
        let root = tmp.path().join(".hermes");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("config.yaml"),
            "bot_peers:\n  spark:\n    url: http://spark.lan:8377/\n    note: homelab\n  BAD:\n    url: ftp://x\n  other:\n    url: https://other.example\n",
        )
        .unwrap();
        let roster = discover_roster(&root);
        assert_eq!(
            roster.peers.keys().cloned().collect::<Vec<_>>(),
            vec!["other", "spark"]
        );
        let spark = &roster.peers["spark"];
        assert_eq!(spark.url, "http://spark.lan:8377");
        assert_eq!(spark.note, "homelab");
        assert_eq!(spark.key_env, "HERMES_PEER_SPARK_KEY");
        assert!(
            roster.protocol_section().is_empty(),
            "no managed profile -> silent"
        );
    }

    #[test]
    fn strip_legacy_protocol_is_idempotent() {
        let text = "# Me\n\n## Messaging other agents\nold plugin text\n\n## Next\nkeep\n";
        assert_eq!(strip_legacy_protocol(text), "# Me\n\n## Next\nkeep\n");
        assert_eq!(strip_legacy_protocol("# Me\n"), "# Me\n");
    }
}
