//! `hermes peer` — local registry management for peer Hermes gateways.
//!
//! `add`/`set`, `list`/`ls` and `remove`/`rm` mirror upstream
//! `hermes_cli/subcommands/peer.py` over `config.yaml` (`bot_peers`) and the profile `.env`
//! (`HERMES_PEER_<NAME>_KEY`). The remote DM/run control surface needs a live peer gateway
//! API server and answers an explicit parity error instead of pretending to deliver.

use std::path::Path;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document as doc;
use serde_json::{Map, Value};

#[derive(Subcommand)]
pub enum PeerAction {
    /// Register (or update) a peer gateway.
    #[command(visible_alias = "set")]
    Add {
        /// Peer name (lowercase slug, e.g. spark, homelab).
        name: String,
        /// Peer gateway base URL, e.g. http://spark.lan:8377.
        #[arg(long)]
        url: String,
        /// The peer's API_SERVER_KEY (stored in the profile .env).
        #[arg(long, default_value = "")]
        key: String,
        /// Optional description.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// List registered peers.
    #[command(visible_alias = "ls")]
    List,
    /// Remove a peer from the local registry.
    #[command(visible_alias = "rm")]
    Remove {
        /// Peer name.
        name: String,
    },
    /// Message an agent on a peer gateway (not ported in this build).
    Dm {
        /// `<peer>` or `<peer>/<agent>`.
        target: String,
        /// Message text.
        message: Option<String>,
        /// Emit a JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Start an asynchronous peer turn (not ported in this build).
    Run {
        /// `<peer>` or `<peer>/<agent>`.
        target: String,
        /// Message text.
        message: Option<String>,
        /// Stable retry key.
        #[arg(long)]
        idempotency_key: Option<String>,
        /// Emit a JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Read the status of an asynchronous peer run (not ported in this build).
    Status {
        /// `<peer>` or `<peer>/<agent>`.
        target: String,
        /// Run ID returned by `hermes peer run`.
        run_id: String,
        /// Emit a JSON result.
        #[arg(long)]
        json: bool,
    },
    /// Stop an asynchronous peer run (not ported in this build).
    Stop {
        /// `<peer>` or `<peer>/<agent>`.
        target: String,
        /// Run ID returned by `hermes peer run`.
        run_id: String,
        /// Emit a JSON result.
        #[arg(long)]
        json: bool,
    },
}

fn peer_key_env(name: &str) -> String {
    format!("HERMES_PEER_{}_KEY", name.to_uppercase().replace('-', "_"))
}

fn valid_peer_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn load_peers(root: &Path) -> Result<Map<String, Value>> {
    let text = crate::profiles::read_config(root)?;
    let config = doc::parse_document(&text).context("parse profile config")?;
    Ok(doc::get_path(&config, "bot_peers")?
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default())
}

fn save_peers(root: &Path, peers: &Map<String, Value>) -> Result<()> {
    let text = crate::profiles::read_config(root)?;
    let updated = doc::set_text(&text, "bot_peers", &Value::Object(peers.clone()), false)
        .context("write bot_peers")?;
    crate::config_cmd::write_config(root, &updated)
}

fn peer_secret(root: &Path, name: &str) -> bool {
    let key = peer_key_env(name);
    ProfileEnv::load(root)
        .resolve(&key, |name| std::env::var(name).ok())
        .is_some_and(|value| !value.trim().is_empty())
}

fn usage_error(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(2)
}

fn add(root: &Path, name: &str, url: &str, key: &str, note: &str) -> Result<()> {
    let name = name.trim().to_lowercase();
    if !valid_peer_name(&name) {
        usage_error(&format!(
            "Invalid peer name: {name:?} (lowercase, digits, -, _; max 64)"
        ));
    }
    let url = url.trim();
    let lower = url.to_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        usage_error("Peer --url must be an http(s) gateway base URL, e.g. http://spark.lan:8377");
    }
    let url = url.trim_end_matches('/').to_owned();
    let mut peers = load_peers(root)?;
    let mut entry = Map::new();
    entry.insert("url".to_owned(), Value::String(url.clone()));
    let note = note.trim();
    if !note.is_empty() {
        entry.insert("note".to_owned(), Value::String(note.to_owned()));
    }
    peers.insert(name.clone(), Value::Object(entry));
    save_peers(root, &peers)?;
    let key = key.trim();
    let env_name = peer_key_env(&name);
    if key.is_empty() {
        println!(
            "Peer '{name}' saved ({url}). No key given — set the peer's API_SERVER_KEY with:\n  hermes peer add {name} --url {url} --key <key>\n  (or add {env_name}=<key> to ~/.hermes/.env)"
        );
    } else {
        crate::config_cmd::set_env_value(root, &env_name, key)
            .context("store the peer key in the profile .env")?;
        println!("Peer '{name}' saved ({url}) — key stored as {env_name} in ~/.hermes/.env");
    }
    Ok(())
}

fn list(root: &Path) -> Result<()> {
    let peers = load_peers(root)?;
    if peers.is_empty() {
        println!(
            "No peers registered. Add one: hermes peer add <name> --url http://host:port --key <API_SERVER_KEY>"
        );
        return Ok(());
    }
    let mut names: Vec<&String> = peers.keys().collect();
    names.sort();
    for name in names {
        let entry = peers.get(name).and_then(Value::as_object);
        let url = entry
            .and_then(|entry| entry.get("url"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        let has_key = if peer_secret(root, name) {
            "key set".to_owned()
        } else {
            format!("NO KEY ({} unset)", peer_key_env(name))
        };
        let note = entry
            .and_then(|entry| entry.get("note"))
            .and_then(Value::as_str)
            .filter(|note| !note.is_empty())
            .map(|note| format!(" — {note}"))
            .unwrap_or_default();
        println!("{name}\t{url}\t[{has_key}]{note}");
    }
    Ok(())
}

fn remove(root: &Path, name: &str) -> Result<()> {
    let name = name.trim().to_lowercase();
    let mut peers = load_peers(root)?;
    if !peers.contains_key(&name) {
        eprintln!("No peer named '{name}'.");
        std::process::exit(1);
    }
    peers.remove(&name);
    save_peers(root, &peers)?;
    let env_name = peer_key_env(&name);
    println!(
        "Peer '{name}' removed (its {env_name} entry in .env is kept; delete it manually if unused)."
    );
    Ok(())
}

fn remote_parity(verb: &str) -> Result<()> {
    bail!(
        "hermes peer {verb} is not supported by this port yet: it requires a live peer gateway API server. Local `hermes peer add|list|remove` is available."
    )
}

pub fn run(root: &Path, action: Option<PeerAction>) -> Result<()> {
    match action {
        None => list(root),
        Some(PeerAction::Add {
            name,
            url,
            key,
            note,
        }) => add(root, &name, &url, &key, &note),
        Some(PeerAction::List) => list(root),
        Some(PeerAction::Remove { name }) => remove(root, &name),
        Some(PeerAction::Dm { .. }) => remote_parity("dm"),
        Some(PeerAction::Run { .. }) => remote_parity("run"),
        Some(PeerAction::Status { .. }) => remote_parity("status"),
        Some(PeerAction::Stop { .. }) => remote_parity("stop"),
    }
}
