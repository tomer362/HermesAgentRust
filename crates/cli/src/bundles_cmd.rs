//! `hermes bundles` — create, list, show and delete skill bundles.
//!
//! Ports the local management slice of upstream `hermes_cli/bundles.py` and
//! `agent/skill_bundles.py`: bundles are small YAML files under `<profile>/skill-bundles`
//! (or `HERMES_BUNDLES_DIR`), each naming one or more skills. Bundle invocation and gateway
//! loading remain gaps.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
struct Bundle {
    name: String,
    slug: String,
    skills: Vec<String>,
    path: PathBuf,
    description: String,
    instruction: String,
}

/// Print `message` and exit 1, as upstream's `_fail` (rich markup is plain without a terminal).
fn fail(message: &str) -> ! {
    println!("{message}");
    std::process::exit(1);
}

fn invalid_chars() -> &'static Regex {
    static INVALID: OnceLock<Regex> = OnceLock::new();
    INVALID.get_or_init(|| Regex::new(r"[^\w-]").expect("invalid-character pattern is valid"))
}

fn multi_hyphen() -> &'static Regex {
    static MULTI: OnceLock<Regex> = OnceLock::new();
    MULTI.get_or_init(|| Regex::new(r"-{2,}").expect("multi-hyphen pattern is valid"))
}

/// Normalize a bundle name to its slash-command slug (`Foo Bar` -> `foo-bar`).
fn slugify(name: &str) -> String {
    let lower = name.to_lowercase().replace([' ', '_'], "-");
    let cleaned = invalid_chars().replace_all(&lower, "");
    multi_hyphen()
        .replace_all(&cleaned, "-")
        .trim_matches('-')
        .to_owned()
}

fn bundles_dir(root: &Path) -> PathBuf {
    env::var_os("HERMES_BUNDLES_DIR")
        .map(PathBuf::from)
        .map(|path| {
            let text = path.to_str().unwrap_or_default();
            if let Some(home) = std::env::var_os("HOME") {
                if text == "~" {
                    return PathBuf::from(home);
                }
                if let Some(rest) = text.strip_prefix("~/") {
                    return Path::new(&home).join(rest);
                }
            }
            path
        })
        .unwrap_or_else(|| root.join("skill-bundles"))
}

fn bundle_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension == "yaml" || extension == "yml")
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn load_bundle(path: &Path) -> Option<Bundle> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let data = hermes_config::document::parse_document(text).ok()?;
    let name = data
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("")
        });
    if name.is_empty() {
        return None;
    }
    let skills = data
        .get("skills")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|skill| !skill.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if skills.is_empty() {
        return None;
    }
    let slug = slugify(name);
    if slug.is_empty() {
        return None;
    }
    let description = data
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Load {} skills as a bundle", skills.len()));
    let instruction = data
        .get("instruction")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    Some(Bundle {
        name: name.to_owned(),
        slug,
        skills,
        path: path.to_path_buf(),
        description,
        instruction,
    })
}

/// Bundles sorted by slug; a duplicate slug keeps the first file alphabetically.
fn scan(root: &Path) -> Vec<Bundle> {
    let mut by_slug = BTreeMap::new();
    for path in bundle_files(&bundles_dir(root)) {
        let Some(bundle) = load_bundle(&path) else {
            eprintln!(
                "Bundle {} is invalid or has no skills; skipping",
                path.display()
            );
            continue;
        };
        by_slug.entry(bundle.slug.clone()).or_insert(bundle);
    }
    by_slug.into_values().collect()
}

pub fn list(root: &Path) -> Result<()> {
    let bundles = scan(root);
    let dir = bundles_dir(root);
    if bundles.is_empty() {
        println!(
            "No bundles installed yet. Create one with:\n  hermes bundles create <name> --skill skill1 --skill skill2\nBundles directory: {}",
            dir.display()
        );
        return Ok(());
    }
    println!("Skill Bundles ({})", bundles.len());
    println!(
        "{:<24} {:<24} {:>7}  Description",
        "Command", "Name", "Skills"
    );
    println!("{}", "\u{2500}".repeat(110));
    for bundle in bundles {
        println!(
            "{:<24} {:<24} {:>7}  {}",
            format!("/{}", bundle.slug),
            bundle.name,
            bundle.skills.len(),
            bundle.description
        );
    }
    println!("\nBundles directory: {}", dir.display());
    Ok(())
}

pub fn show(root: &Path, name: &str) -> Result<()> {
    let slug = slugify(name);
    let Some(bundle) = scan(root).into_iter().find(|bundle| bundle.slug == slug) else {
        fail(&format!("Bundle '{name}' not found."));
    };
    println!("/{}  {}", bundle.slug, bundle.name);
    if !bundle.description.is_empty() {
        println!("  {}", bundle.description);
    }
    println!("  File: {}", bundle.path.display());
    println!("  Skills ({}):", bundle.skills.len());
    for skill in &bundle.skills {
        println!("    - {skill}");
    }
    if !bundle.instruction.is_empty() {
        println!("  Instruction:\n    {}", bundle.instruction);
    }
    Ok(())
}

pub fn create(
    root: &Path,
    name: &str,
    skills: &[String],
    description: &str,
    instruction: &str,
    force: bool,
) -> Result<()> {
    let mut skills = skills.to_vec();
    if skills.is_empty() {
        // Interactive prompt for skills if none were passed on the CLI.
        println!(
            "No skills passed via --skill. Enter one skill name per line.\nSubmit an empty line to finish."
        );
        loop {
            print!("skill> ");
            std::io::Write::flush(&mut std::io::stdout())?;
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) | Err(_) => fail("\nCancelled."),
                Ok(_) => {}
            }
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            skills.push(line.to_owned());
        }
    }
    if skills.is_empty() {
        fail("A bundle must reference at least one skill.");
    }
    let name = name.trim();
    if name.is_empty() {
        fail("Bundle name is required");
    }
    let skills = skills
        .iter()
        .map(|skill| skill.trim())
        .filter(|skill| !skill.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if skills.is_empty() {
        fail("Bundle must reference at least one skill");
    }
    let slug = slugify(name);
    if slug.is_empty() {
        fail(&format!("Bundle name '{name}' normalizes to an empty slug"));
    }
    let dir = bundles_dir(root);
    let path = dir.join(format!("{slug}.yaml"));
    if path.exists() && !force {
        fail(&format!(
            "Bundle already exists at {}\nPass --force to overwrite.",
            path.display()
        ));
    }
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let mut payload = json!({"name": name, "skills": skills});
    if let Value::Object(map) = &mut payload {
        let description = description.trim();
        let instruction = instruction.trim();
        if !description.is_empty() {
            map.insert(
                "description".to_owned(),
                Value::String(description.to_owned()),
            );
        }
        if !instruction.is_empty() {
            map.insert(
                "instruction".to_owned(),
                Value::String(instruction.to_owned()),
            );
        }
    }
    let text = hermes_config::document::render_value(&payload, false);
    let mut temporary = tempfile::NamedTempFile::new_in(&dir)?;
    std::io::Write::write_all(&mut temporary, format!("{text}\n").as_bytes())?;
    temporary
        .persist(&path)
        .with_context(|| format!("write {}", path.display()))?;
    println!("Created bundle: {}", path.display());
    println!("  Invoke with: /{slug}  (loads {} skills)", skills.len());
    Ok(())
}

pub fn delete(root: &Path, name: &str) -> Result<()> {
    let slug = slugify(name);
    if slug.is_empty() {
        fail(&format!("Bundle name '{name}' normalizes to an empty slug"));
    }
    let path = bundles_dir(root).join(format!("{slug}.yaml"));
    if !path.exists() {
        fail(&format!("No bundle at {}", path.display()));
    }
    fs::remove_file(&path).with_context(|| format!("delete {}", path.display()))?;
    println!("Deleted bundle: {}", path.display());
    Ok(())
}

pub fn reload(root: &Path) -> Result<()> {
    let bundles = scan(root);
    println!("No changes. {} bundle(s) loaded.", bundles.len());
    Ok(())
}
