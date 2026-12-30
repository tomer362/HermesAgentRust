//! Hermes-managed Node lookup for the local-backend `.js`/`.ts` lint tier.
//!
//! Upstream runs `node --check` / `npx tsc --noEmit` under PM's installed
//! Node/npm (`with_hermes_node_path({"PATH": ""})`), never the user's PATH
//! copy. This reads PM's `facts.json` read-only and composes the same PATH
//! prefix (npm first, then its dependency node); it never installs.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::servers::hermes_home;

pub fn path_separator() -> char {
    if cfg!(windows) { ';' } else { ':' }
}

fn store_root() -> PathBuf {
    if let Some(runtime) = env::var_os("HERMES_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(runtime);
    }
    hermes_home().join("tools")
}

fn resolve_store_token(value: &str, store: &Path) -> String {
    value.replace("{{store}}", &store.to_string_lossy())
}

fn fact_dirs(store: &Path, fact: &Value) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path_value) = fact.get("env").and_then(|env| env.get("PATH")) {
        match path_value {
            Value::String(text) => {
                let resolved = resolve_store_token(text, store);
                dirs.extend(env::split_paths(&resolved));
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        dirs.push(PathBuf::from(resolve_store_token(text, store)));
                    }
                }
            }
            _ => {}
        }
    }
    if dirs.is_empty()
        && let Some(entry) = fact.get("entry").and_then(Value::as_str)
    {
        let entry = store.join(entry);
        if cfg!(windows) {
            dirs.push(entry);
        } else {
            dirs.push(entry.join("bin"));
        }
    }
    dirs
}

/// Managed Node/npm PATH directories from PM's installed facts.
pub fn managed_node_dirs() -> Vec<PathBuf> {
    managed_node_dirs_in(&store_root())
}

/// Managed Node/npm PATH directories from an explicit PM store root.
pub fn managed_node_dirs_in(store: &Path) -> Vec<PathBuf> {
    let Ok(source) = fs::read_to_string(store.join("facts.json")) else {
        return Vec::new();
    };
    let Ok(facts) = serde_json::from_str::<Value>(&source) else {
        return Vec::new();
    };
    let Some(packages) = facts.get("packages").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    // Dependents first: npm's pinned shim must win over node's bundled copy.
    for name in ["npm", "node"] {
        let Some(fact) = packages.get(name) else {
            continue;
        };
        if fact.get("entry").is_none() && fact.get("env").is_none() {
            continue;
        }
        for dir in fact_dirs(store, fact) {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Compose a child environment with the managed Node PATH prefix.
pub fn managed_node_env(dirs: &[PathBuf]) -> HashMap<String, String> {
    let mut env_map: HashMap<String, String> = env::vars().collect();
    if !dirs.is_empty() {
        let mut path_dirs: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
        if let Some(existing) = env_map.get("PATH").cloned()
            && !existing.is_empty()
        {
            path_dirs.push(existing);
        }
        env_map.insert(
            "PATH".to_owned(),
            path_dirs.join(&path_separator().to_string()),
        );
    }
    env_map
}
