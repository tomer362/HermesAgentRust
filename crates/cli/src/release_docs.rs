//! Documentation and release-page metadata generation.
//!
//! Bounded ports of `website/scripts/generate-llms-txt.py`,
//! `website/scripts/check_doc_links.py` and `scripts/releases/downloads_page.py`.
//! All outputs are deterministic from local files and injected values; no network is used.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::Value;

use crate::release_candidate::{
    channel_for_release_tag, public_url_for, staging_key_for, validate_bundle_env,
};
use crate::release_metadata::{
    canary_timestamp, compare_release_versions, is_commit_tag, parse_attempt_ref,
    published_canary_timestamp, release_version,
};

pub const DEFAULT_SITE_BASE: &str = "https://hermes-agent.nousresearch.com/docs";
pub const DEFAULT_REPO: &str = "NousResearch/hermes-agent";

const DOC_EXTS: [&str; 2] = [".md", ".mdx"];
const SKILL_CATALOG: [&str; 2] = ["user-guide/skills/bundled", "user-guide/skills/optional"];
const MISC_SECTION: &str = "More";
const ABSORB: [(&str, &[&str]); 8] = [
    ("Getting Started", &["getting-started"]),
    ("Messaging Platforms", &["user-guide/messaging"]),
    ("Core Features", &["user-guide/features"]),
    ("Using Hermes", &["user-guide"]),
    ("Integrations", &["integrations"]),
    ("Guides & Tutorials", &["guides"]),
    ("Developer Guide", &["developer-guide"]),
    ("Reference", &["reference"]),
];

type CuratedSection = (
    &'static str,
    &'static [(&'static str, &'static str, Option<&'static str>)],
);

const SECTIONS: &[CuratedSection] = &[
    (
        "Getting Started",
        &[
            ("getting-started/installation", "Installation", None),
            ("getting-started/quickstart", "Quickstart", None),
            ("getting-started/learning-path", "Learning Path", None),
            ("getting-started/updating", "Updating", None),
            ("getting-started/nix-setup", "Nix Setup", None),
        ],
    ),
    (
        "Using Hermes",
        &[
            ("user-guide/cli", "CLI", None),
            ("user-guide/tui", "TUI (Ink terminal UI)", None),
            ("user-guide/configuration", "Configuration", None),
            ("user-guide/configuring-models", "Configuring Models", None),
            ("user-guide/sessions", "Sessions", None),
            ("user-guide/profiles", "Profiles", None),
            ("user-guide/git-worktrees", "Git Worktrees", None),
            ("user-guide/docker", "Docker Backend", None),
            ("user-guide/security", "Security", None),
            (
                "user-guide/checkpoints-and-rollback",
                "Checkpoints & Rollback",
                None,
            ),
        ],
    ),
    (
        "Core Features",
        &[
            ("user-guide/features/overview", "Features Overview", None),
            ("user-guide/features/tools", "Tools", None),
            ("user-guide/features/skills", "Skills System", None),
            ("user-guide/features/curator", "Curator", None),
            ("user-guide/features/memory", "Memory", None),
            (
                "user-guide/features/memory-providers",
                "Memory Providers",
                None,
            ),
            ("user-guide/features/context-files", "Context Files", None),
            (
                "user-guide/features/context-references",
                "Context References",
                None,
            ),
            (
                "user-guide/features/personality",
                "Personality & SOUL.md",
                None,
            ),
            ("user-guide/features/plugins", "Plugins", None),
            (
                "user-guide/features/built-in-plugins",
                "Built-in Plugins",
                None,
            ),
        ],
    ),
    (
        "Automation",
        &[
            ("user-guide/features/cron", "Cron Jobs", None),
            ("user-guide/features/delegation", "Delegation", None),
            ("user-guide/features/kanban", "Kanban Multi-Agent", None),
            (
                "user-guide/features/kanban-tutorial",
                "Kanban Tutorial",
                None,
            ),
            ("user-guide/features/goals", "Persistent Goals", None),
            ("user-guide/features/code-execution", "Code Execution", None),
            ("user-guide/features/hooks", "Hooks", None),
            (
                "user-guide/features/batch-processing",
                "Batch Processing",
                None,
            ),
        ],
    ),
    (
        "Media & Web",
        &[
            ("user-guide/features/voice-mode", "Voice Mode", None),
            ("user-guide/features/browser", "Browser", None),
            ("user-guide/features/vision", "Vision", None),
            (
                "user-guide/features/image-generation",
                "Image Generation",
                None,
            ),
            ("user-guide/features/tts", "Text-to-Speech", None),
        ],
    ),
    (
        "Messaging Platforms",
        &[
            ("user-guide/messaging", "Overview", None),
            ("user-guide/messaging/telegram", "Telegram", None),
            ("user-guide/messaging/discord", "Discord", None),
            ("user-guide/messaging/slack", "Slack", None),
            ("user-guide/messaging/whatsapp", "WhatsApp", None),
            ("user-guide/messaging/signal", "Signal", None),
            ("user-guide/messaging/email", "Email", None),
            ("user-guide/messaging/sms", "SMS", None),
            ("user-guide/messaging/matrix", "Matrix", None),
            ("user-guide/messaging/mattermost", "Mattermost", None),
            ("user-guide/messaging/homeassistant", "Home Assistant", None),
            ("user-guide/messaging/webhooks", "Webhooks", None),
        ],
    ),
    (
        "Integrations",
        &[
            ("integrations", "Integrations Overview", None),
            ("integrations/providers", "Providers", None),
            (
                "user-guide/features/mcp",
                "MCP (Model Context Protocol)",
                None,
            ),
            (
                "user-guide/features/acp",
                "ACP (Agent Context Protocol)",
                None,
            ),
            ("user-guide/features/api-server", "API Server", None),
            ("user-guide/features/honcho", "Honcho Memory", None),
            (
                "user-guide/features/provider-routing",
                "Provider Routing",
                None,
            ),
            (
                "user-guide/features/fallback-providers",
                "Fallback Providers",
                None,
            ),
            (
                "user-guide/features/credential-pools",
                "Credential Pools",
                None,
            ),
        ],
    ),
    (
        "Guides & Tutorials",
        &[
            ("guides/tips", "Tips & Best Practices", None),
            ("guides/local-llm-on-mac", "Local LLMs on Mac", None),
            ("guides/daily-briefing-bot", "Daily Briefing Bot", None),
            (
                "guides/team-telegram-assistant",
                "Team Telegram Assistant",
                None,
            ),
            (
                "guides/python-library",
                "Use Hermes as a Python Library",
                None,
            ),
            ("guides/use-mcp-with-hermes", "Use MCP with Hermes", None),
            (
                "guides/use-voice-mode-with-hermes",
                "Use Voice Mode with Hermes",
                None,
            ),
            (
                "guides/use-soul-with-hermes",
                "Use SOUL.md with Hermes",
                None,
            ),
            ("guides/automate-with-cron", "Automate with Cron", None),
            ("guides/work-with-skills", "Work with Skills", None),
            ("guides/delegation-patterns", "Delegation Patterns", None),
            (
                "guides/github-pr-review-agent",
                "GitHub PR Review Agent",
                None,
            ),
        ],
    ),
    (
        "Developer Guide",
        &[
            ("developer-guide/contributing", "Contributing", None),
            ("developer-guide/architecture", "Architecture", None),
            ("developer-guide/agent-loop", "Agent Loop", None),
            ("developer-guide/prompt-assembly", "Prompt Assembly", None),
            (
                "developer-guide/context-compression-and-caching",
                "Context Compression & Caching",
                None,
            ),
            (
                "developer-guide/gateway-internals",
                "Gateway Internals",
                None,
            ),
            ("developer-guide/session-storage", "Session Storage", None),
            ("developer-guide/provider-runtime", "Provider Runtime", None),
            ("developer-guide/adding-tools", "Adding Tools", None),
            ("developer-guide/adding-providers", "Adding Providers", None),
            (
                "developer-guide/adding-platform-adapters",
                "Adding Platform Adapters",
                None,
            ),
            ("developer-guide/creating-skills", "Creating Skills", None),
            (
                "developer-guide/extending-the-cli",
                "Extending the CLI",
                None,
            ),
        ],
    ),
    (
        "Reference",
        &[
            ("reference/cli-commands", "CLI Commands", None),
            ("reference/slash-commands", "Slash Commands", None),
            ("reference/profile-commands", "Profile Commands", None),
            (
                "reference/environment-variables",
                "Environment Variables",
                None,
            ),
            ("reference/tools-reference", "Tools Reference", None),
            ("reference/toolsets-reference", "Toolsets Reference", None),
            (
                "reference/mcp-config-reference",
                "MCP Config Reference",
                None,
            ),
            ("reference/model-catalog", "Model Catalog", None),
            (
                "reference/skills-catalog",
                "Bundled Skills Catalog",
                Some("Table of all ~90 skills bundled with Hermes"),
            ),
            (
                "reference/optional-skills-catalog",
                "Optional Skills Catalog",
                Some("Table of ~60 additional installable skills"),
            ),
            ("reference/faq", "FAQ & Troubleshooting", None),
        ],
    ),
];

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid static regex")
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 {
        let first = trimmed.as_bytes()[0] as char;
        let last = trimmed.as_bytes()[trimmed.len() - 1] as char;
        if first == last && (first == '\'' || first == '"') {
            return trimmed[1..trimmed.len() - 1].to_owned();
        }
    }
    trimmed.to_owned()
}

/// Read frontmatter `title`/`description` and body markdown (`read_frontmatter`).
pub fn read_frontmatter(path: &Path) -> Result<(BTreeMap<String, String>, String)> {
    let mut text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    if text.starts_with('\u{feff}') {
        text = text.trim_start_matches('\u{feff}').to_owned();
    }
    let frontmatter_re = regex(r"(?s)^---\s*\n(.*?)\n---\s*\n");
    let mut meta = BTreeMap::new();
    let mut body = text.clone();
    if let Some(captures) = frontmatter_re.captures(&text) {
        let frontmatter = captures[1].to_owned();
        body = text[captures.get(0).unwrap().end()..].to_owned();
        for (key, pattern) in [
            ("description", r"(?m)^description:\s*(.+?)\s*$"),
            ("title", r"(?m)^title:\s*(.+?)\s*$"),
        ] {
            if let Some(captures) = regex(pattern).captures(&frontmatter) {
                meta.insert(key.to_owned(), unquote(&captures[1]));
            }
        }
    }
    if path.extension().and_then(|ext| ext.to_str()) == Some("mdx") {
        let import_re = regex(r"(?m)^(?:import|export)\s.*\n?");
        body = import_re.replace_all(&body, "").into_owned();
    }
    Ok((meta, body))
}

fn collect_doc_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    fn walk(current: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(current)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                walk(&path, out)?;
            } else if file_type.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext == "md" || ext == "mdx")
            {
                out.push(path);
            }
        }
        Ok(())
    }
    walk(root, &mut paths)?;
    Ok(paths)
}

/// `slug_for`: URL slug for a doc path relative to the docs root.
pub fn slug_for(docs_root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(docs_root).unwrap_or(path);
    let mut components: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if let Some(last) = components.last_mut() {
        let stem = last
            .rsplit_once('.')
            .map(|(stem, _)| stem)
            .unwrap_or(last)
            .to_owned();
        *last = stem;
    }
    if components.last().map(String::as_str) == Some("index") {
        components.pop();
    }
    components.join("/")
}

fn doc_path_for(docs_root: &Path, slug: &str) -> Option<PathBuf> {
    for ext in DOC_EXTS {
        for candidate in [
            docs_root.join(format!("{slug}{ext}")),
            docs_root.join(slug).join(format!("index{ext}")),
        ] {
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `iter_docs`: every indexable page slug, sorted (skill catalog pages excluded).
pub fn iter_docs(docs_root: &Path) -> Result<Vec<String>> {
    let mut slugs = BTreeSet::new();
    for path in collect_doc_paths(docs_root)? {
        let slug = slug_for(docs_root, &path);
        if !slug.is_empty() && !SKILL_CATALOG.iter().any(|prefix| slug.starts_with(prefix)) {
            slugs.insert(slug);
        }
    }
    Ok(slugs.into_iter().collect())
}

/// `section_for`: fallback section for an uncurated slug.
pub fn section_for(slug: &str) -> &'static str {
    for (section, prefixes) in ABSORB {
        if prefixes
            .iter()
            .any(|prefix| slug == *prefix || slug.starts_with(&format!("{prefix}/")))
        {
            return section;
        }
    }
    MISC_SECTION
}

fn resolve_meta(docs_root: &Path, slug: &str) -> Result<(String, String)> {
    let Some(path) = doc_path_for(docs_root, slug) else {
        return Ok((slug.to_owned(), String::new()));
    };
    let (meta, body) = read_frontmatter(&path)?;
    let title = meta.get("title").cloned().or_else(|| {
        regex(r"(?m)^#\s+(.+?)\s*$")
            .captures(&body)
            .map(|captures| captures[1].to_owned())
    });
    let title = title.unwrap_or_else(|| {
        slug.rsplit('/')
            .next()
            .unwrap_or(slug)
            .split(['-', '_'])
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    });
    Ok((title, meta.get("description").cloned().unwrap_or_default()))
}

fn entry(site_base: &str, slug: &str, title: &str, desc: &str) -> String {
    let url = format!("{}/{slug}", site_base.trim_end_matches('/'));
    if desc.is_empty() {
        format!("- [{title}]({url})")
    } else {
        format!("- [{title}]({url}): {desc}")
    }
}

/// Build the `llms.txt` docs index (`emit_llms_index`).
pub fn render_llms_index(docs_root: &Path, site_base: &str) -> Result<String> {
    let site_base = site_base.trim_end_matches('/');
    let curated: BTreeSet<&str> = SECTIONS
        .iter()
        .flat_map(|(_, items)| items.iter().map(|(slug, _, _)| *slug))
        .collect();
    let mut absorbed: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for slug in iter_docs(docs_root)? {
        if !curated.contains(slug.as_str()) {
            absorbed.entry(section_for(&slug)).or_default().push(slug);
        }
    }
    let mut lines: Vec<String> = vec![
        "# Hermes Agent".to_owned(),
        String::new(),
        "> The self-improving AI agent built by Nous Research. A terminal-native autonomous coding and task agent with persistent memory, agent-created skills, and a messaging gateway that lives on 21+ messaging platforms — 19 native to the gateway plus IRC and Microsoft Teams via plugins (Telegram, Discord, Slack, SMS, Matrix, ...). Runs on local, Docker, SSH, Daytona, Modal, Vercel Sandbox or plugin backends. Works with Nous Portal, OpenRouter, OpenAI, Anthropic, Google, or any OpenAI-compatible endpoint.".to_owned(),
        String::new(),
        "Install: `curl -fsSL https://raw.githubusercontent.com/NousResearch/hermes-agent/main/scripts/install.sh | bash`  (Linux, macOS, WSL2)".to_owned(),
        String::new(),
        "Repo: https://github.com/NousResearch/hermes-agent".to_owned(),
        String::new(),
    ];
    for (section, items) in SECTIONS {
        lines.push(format!("## {section}"));
        lines.push(String::new());
        for (slug, title, desc_override) in *items {
            let desc = match desc_override {
                Some(desc) => (*desc).to_owned(),
                None => resolve_meta(docs_root, slug)?.1,
            };
            lines.push(entry(site_base, slug, title, &desc));
        }
        for slug in absorbed.remove(section).unwrap_or_default() {
            let (title, desc) = resolve_meta(docs_root, &slug)?;
            lines.push(entry(site_base, &slug, &title, &desc));
        }
        lines.push(String::new());
    }
    for (section, slugs) in absorbed {
        lines.push(format!("## {section}"));
        lines.push(String::new());
        for slug in slugs {
            let (title, desc) = resolve_meta(docs_root, &slug)?;
            lines.push(entry(site_base, &slug, &title, &desc));
        }
        lines.push(String::new());
    }
    Ok(format!("{}\n", lines.join("\n").trim_end()))
}

/// Build the `llms-full.txt` concatenation (`emit_llms_full`).
pub fn render_llms_full(docs_root: &Path, source_prefix: &str) -> Result<String> {
    let source_prefix = source_prefix.trim_end_matches('/');
    let mut seen = BTreeSet::new();
    let mut chunks: Vec<String> = vec![
        "# Hermes Agent — Full Documentation\n".to_owned(),
        "This file is the entire Hermes Agent documentation concatenated for LLM context ingestion. Section order reflects docs-site navigation: Getting Started, Using Hermes, Features, Messaging, Integrations, Guides, Developer Guide, Reference, then everything else.\n".to_owned(),
        "Canonical site: https://hermes-agent.nousresearch.com/docs\n".to_owned(),
        "Short index: https://hermes-agent.nousresearch.com/docs/llms.txt\n".to_owned(),
        "\n---\n\n".to_owned(),
    ];
    let mut emit_file = |slug: &str| -> Result<()> {
        let Some(path) = doc_path_for(docs_root, slug) else {
            return Ok(());
        };
        if seen.contains(&path) {
            return Ok(());
        }
        seen.insert(path.clone());
        let (title, _desc) = resolve_meta(docs_root, slug)?;
        let (_meta, body) = read_frontmatter(&path)?;
        let relative = path
            .strip_prefix(docs_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        chunks.push(format!("<!-- source: {source_prefix}/{relative} -->\n"));
        chunks.push(format!("# {title}\n\n"));
        chunks.push(format!("{}\n\n---\n\n", body.trim_end()));
        Ok(())
    };
    for (_section, items) in SECTIONS {
        for (slug, _title, _desc) in *items {
            emit_file(slug)?;
        }
    }
    for slug in iter_docs(docs_root)? {
        emit_file(&slug)?;
    }
    Ok(format!("{}\n", chunks.join("").trim_end()))
}

/// Write both llms files into `output_dir`, returning byte sizes `(index, full)`.
pub fn write_llms_files(
    docs_root: &Path,
    output_dir: &Path,
    site_base: &str,
    source_prefix: &str,
) -> Result<(usize, usize)> {
    fs::create_dir_all(output_dir)?;
    let index = render_llms_index(docs_root, site_base)?;
    let full = render_llms_full(docs_root, source_prefix)?;
    fs::write(output_dir.join("llms.txt"), index.as_bytes())?;
    fs::write(output_dir.join("llms-full.txt"), full.as_bytes())?;
    Ok((index.len(), full.len()))
}

// --- Documentation link checker --------------------------------------------------------

const GENERATED_PREFIXES: [&str; 2] = ["user-guide/skills/bundled/", "user-guide/skills/optional/"];
const GENERATED_FILES: [&str; 2] = [
    "reference/skills-catalog.md",
    "reference/optional-skills-catalog.md",
];
const NON_DOC_ROUTE_PREFIXES: [&str; 5] = ["/skills", "/plugins", "/img/", "/llms", "/api/"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkCheckReport {
    pub route_style: Vec<String>,
    pub unresolved: Vec<String>,
    pub rewritten_files: usize,
}

fn is_generated(relative: &str) -> bool {
    GENERATED_PREFIXES
        .iter()
        .any(|prefix| relative.starts_with(prefix))
        || GENERATED_FILES.contains(&relative)
}

fn frontmatter_slug(text: &str) -> Option<String> {
    if !text.starts_with("---") {
        return None;
    }
    let end = text[3..].find("\n---").map(|index| index + 3)?;
    let metadoc = &text[3..end];
    let captures = regex(r"(?m)^slug:\s*(\S+)\s*$").captures(metadoc)?;
    Some(captures[1].trim_matches(['\'', '"']).to_owned())
}

fn route_for(relative: &str, text: &str) -> String {
    if let Some(slug) = frontmatter_slug(text)
        && slug.starts_with('/')
    {
        let trimmed = slug.trim_end_matches('/');
        return if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        };
    }
    let stem = regex(r"\.mdx?$").replace(relative, "").into_owned();
    if stem == "index" {
        return "/".to_owned();
    }
    let stem = stem.strip_suffix("/index").unwrap_or(&stem);
    format!("/{stem}")
}

fn route_map(docs_root: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut routes = BTreeMap::new();
    for path in collect_doc_paths(docs_root)? {
        let relative = path
            .strip_prefix(docs_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let text = fs::read_to_string(&path)?;
        routes.insert(route_for(&relative, &text), path);
    }
    Ok(routes)
}

fn normalize_route(target: &str) -> (String, String) {
    let cut = [target.find('#'), target.find('?')]
        .into_iter()
        .flatten()
        .min();
    let (mut route, suffix) = match cut {
        Some(index) => (target[..index].to_owned(), target[index..].to_owned()),
        None => (target.to_owned(), String::new()),
    };
    if let Some(rest) = route.strip_prefix("/docs/") {
        route = format!("/{rest}");
    } else if route == "/docs" {
        route = "/".to_owned();
    }
    if route.len() > 1 {
        route = route.trim_end_matches('/').to_owned();
    }
    (route, suffix)
}

fn relative_link(source: &Path, source_root: &Path, target: &Path, target_root: &Path) -> String {
    let target_relative = target.strip_prefix(target_root).unwrap_or(target);
    let virtual_target = source_root.join(target_relative);
    let source_parent = source.parent().unwrap_or(source_root);
    let rel = relative_path(source_parent, &virtual_target);
    if rel.starts_with('.') {
        rel
    } else {
        format!("./{rel}")
    }
}

fn relative_path(from: &Path, to: &Path) -> String {
    let from_components: Vec<_> = from.components().collect();
    let to_components: Vec<_> = to.components().collect();
    let mut common = 0;
    while common < from_components.len()
        && common < to_components.len()
        && from_components[common] == to_components[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_components.len() {
        parts.push("..".to_owned());
    }
    for component in &to_components[common..] {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    parts.join("/")
}

fn process_doc_tree(
    tree: &Path,
    docs_root: &Path,
    website_root: Option<&Path>,
    en_routes: &BTreeMap<String, PathBuf>,
    fix: bool,
    include_generated: bool,
    report: &mut LinkCheckReport,
) -> Result<()> {
    let local_routes = if tree == docs_root {
        en_routes.clone()
    } else {
        route_map(tree)?
    };
    let link_re = regex(r"\]\((/[^)\s]*)\)");
    let fence_re = regex(r"^\s*(```|~~~)");
    let mut tree_unresolved: Vec<String> = Vec::new();
    for path in collect_doc_paths(tree)? {
        let relative = path
            .strip_prefix(tree)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if is_generated(&relative) && !include_generated {
            continue;
        }
        let shown_path = if tree == docs_root {
            relative.clone()
        } else {
            path.strip_prefix(website_root.unwrap_or(tree))
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let text = fs::read_to_string(&path)?;
        let mut in_fence = false;
        let mut replacements: BTreeMap<String, String> = BTreeMap::new();
        for (line_index, line) in text.lines().enumerate() {
            if fence_re.is_match(line) {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            for captures in link_re.captures_iter(line) {
                let whole = captures.get(0).unwrap();
                let prefix = &line[..whole.start()];
                if prefix.matches('`').count() % 2 == 1 {
                    continue;
                }
                let target = &captures[1];
                let (route, suffix) = normalize_route(target);
                if NON_DOC_ROUTE_PREFIXES
                    .iter()
                    .any(|prefix| route.starts_with(prefix))
                {
                    continue;
                }
                let where_text = format!("{shown_path}:{}: {target}", line_index + 1);
                let Some(hit) = local_routes.get(&route).or_else(|| en_routes.get(&route)) else {
                    report.unresolved.push(where_text.clone());
                    tree_unresolved.push(where_text);
                    continue;
                };
                report.route_style.push(where_text);
                if fix {
                    let target_root = if hit.starts_with(tree) {
                        tree
                    } else {
                        docs_root
                    };
                    let relative_target = relative_link(&path, tree, hit, target_root);
                    replacements.insert(
                        whole.as_str().to_owned(),
                        format!("]({relative_target}{suffix})"),
                    );
                }
            }
        }
        if fix && !replacements.is_empty() && tree_unresolved.is_empty() {
            let mut new_text = text;
            for (old, new) in replacements {
                new_text = new_text.replace(&old, &new);
            }
            fs::write(&path, new_text)?;
            report.rewritten_files += 1;
        }
    }
    Ok(())
}

/// Default zh-Hans mirror tree beside a website `docs` root (only when present).
pub fn default_zh_mirror(docs_root: &Path) -> Option<PathBuf> {
    let mirror = docs_root
        .parent()?
        .join("i18n")
        .join("zh-Hans")
        .join("docusaurus-plugin-content-docs/current");
    mirror.is_dir().then_some(mirror)
}

/// Check (and optionally fix) site-route-style links under `docs_root`, automatically including
/// the sibling `i18n/zh-Hans/.../current` mirror when present (upstream `check_doc_links.py`).
pub fn check_doc_links(
    docs_root: &Path,
    fix: bool,
    include_generated: bool,
) -> Result<LinkCheckReport> {
    let mirror = default_zh_mirror(docs_root);
    check_doc_links_with_mirror(docs_root, mirror.as_deref(), fix, include_generated)
}

/// Check/fix route-style links across the EN docs tree and an optional translated mirror tree.
pub fn check_doc_links_with_mirror(
    docs_root: &Path,
    mirror_root: Option<&Path>,
    fix: bool,
    include_generated: bool,
) -> Result<LinkCheckReport> {
    let en_routes = route_map(docs_root)?;
    let website_root = docs_root.parent();
    let mut report = LinkCheckReport::default();
    process_doc_tree(
        docs_root,
        docs_root,
        website_root,
        &en_routes,
        fix,
        include_generated,
        &mut report,
    )?;
    if let Some(mirror) = mirror_root.filter(|mirror| mirror.is_dir()) {
        process_doc_tree(
            mirror,
            docs_root,
            website_root,
            &en_routes,
            fix,
            include_generated,
            &mut report,
        )?;
    }
    Ok(report)
}

// --- Release downloads page ------------------------------------------------------------

const VERIFIED_MSIXBUNDLE_LABEL: &str = "MSIXBUNDLE (automatic updates)";
const SMOKE_SCOPE: &str = "Download availability is independent of smoke status. Each result covers all native legs in that format group. Diagnostic Linux AppImage install/chat smokes run independently of the required table below; unsigned Store envelopes are not install-smoked. No-upload dry tags have no download handoff and are not smoke-qualified.";
const PAGE_STYLE: &str = "body{font:15px/1.5 system-ui,-apple-system,'Segoe UI',sans-serif;margin:2rem auto;max-width:54rem;padding:0 1rem;color:#1a1a1a;background:#fff}h1{font-size:1.4rem}h2{font-size:1.05rem;margin-top:1.75rem}p{color:#444}table{border-collapse:collapse;width:100%}th,td{text-align:left;padding:.45rem .6rem;border-bottom:1px solid #dcdcdc}th{font-weight:600}a{color:#0a58ca}code{font-size:.95em;white-space:pre-wrap;overflow-wrap:anywhere}";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetTableRow {
    pub os: String,
    pub arch: String,
    pub kind: String,
    pub name: String,
}

pub type AssetsByApp = BTreeMap<String, BTreeMap<String, (String, String)>>;

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn html_escape_quote(value: &str) -> String {
    html_escape(value).replace('\'', "&#x27;")
}

fn os_label(os: &str) -> &'static str {
    match os {
        "mac" => "macOS",
        "win" => "Windows",
        _ => "Linux (AppImage)",
    }
}

fn arch_label(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("mac", "arm64") => "Apple Silicon (M-series)",
        ("win", "x64") | ("linux", "x64") => "x86 (64-bit)",
        ("win", "arm64") | ("linux", "arm64") => "ARM (arm64 / aarch64)",
        _ => "Unknown",
    }
}

fn kind_label(ext: &str) -> &'static str {
    match ext {
        "dmg" => "DMG",
        "msixbundle" => "MSIXBUNDLE (manual install and updates)",
        "msix" => "MSIX",
        _ => "AppImage",
    }
}

const ASSET_RE: &str = r"^(?P<app>HermesBundled|HermesLight)-(?P<version>[^-]+)-(?P<os>mac|win|linux)-(?P<arch>x86_64|x64|arm64)\.(?P<ext>dmg|msixbundle|msix|AppImage)$";
const VALID_ASSETS: [(&str, &str, &str); 7] = [
    ("mac", "arm64", "dmg"),
    ("win", "x64", "msixbundle"),
    ("win", "arm64", "msixbundle"),
    ("win", "x64", "msix"),
    ("win", "arm64", "msix"),
    ("linux", "x86_64", "AppImage"),
    ("linux", "arm64", "AppImage"),
];
const ROW_ORDER: [(&str, &str); 5] = [
    ("mac", "arm64"),
    ("win", "x64"),
    ("win", "arm64"),
    ("linux", "x64"),
    ("linux", "arm64"),
];

fn asset_priority(ext: &str) -> u8 {
    match ext {
        "msixbundle" => 2,
        "msix" => 1,
        _ => 0,
    }
}

/// `downloads_page.parse_assets`.
pub fn parse_assets(names: &[String]) -> AssetsByApp {
    let asset_re = regex(ASSET_RE);
    let mut out: AssetsByApp = BTreeMap::from([
        ("HermesBundled".to_owned(), BTreeMap::new()),
        ("HermesLight".to_owned(), BTreeMap::new()),
    ]);
    for name in names {
        let base = name.rsplit('/').next().unwrap_or(name);
        let Some(captures) = asset_re.captures(base) else {
            continue;
        };
        let os = captures.name("os").unwrap().as_str();
        let arch = captures.name("arch").unwrap().as_str();
        let ext = captures.name("ext").unwrap().as_str();
        if !VALID_ASSETS
            .iter()
            .any(|(known_os, known_arch, known_ext)| {
                *known_os == os && *known_arch == arch && *known_ext == ext
            })
        {
            continue;
        }
        let norm_arch = if arch == "x86_64" { "x64" } else { arch };
        let key = format!("{os}/{norm_arch}");
        let app = captures.name("app").unwrap().as_str();
        let slot = out.get_mut(app).unwrap();
        if let Some((_existing_name, existing_ext)) = slot.get(&key)
            && asset_priority(existing_ext) > asset_priority(ext)
        {
            continue;
        }
        slot.insert(key, (name.clone(), ext.to_owned()));
    }
    out
}

/// `downloads_page.table_rows`.
pub fn table_rows(
    assets_by_app: &AssetsByApp,
    windows_autoupdate_verified: bool,
) -> Vec<(String, Vec<AssetTableRow>)> {
    let mut sections = Vec::new();
    for (app, title) in [
        ("HermesBundled", "Hermes Desktop"),
        ("HermesLight", "Hermes Light (remote-only client)"),
    ] {
        let mut rows = Vec::new();
        for (os, arch) in ROW_ORDER {
            let key = format!("{os}/{arch}");
            let Some((name, ext)) = assets_by_app.get(app).and_then(|slot| slot.get(&key)) else {
                continue;
            };
            let kind =
                if windows_autoupdate_verified && app == "HermesBundled" && ext == "msixbundle" {
                    VERIFIED_MSIXBUNDLE_LABEL
                } else {
                    kind_label(ext)
                };
            rows.push(AssetTableRow {
                os: os_label(os).to_owned(),
                arch: arch_label(os, arch).to_owned(),
                kind: kind.to_owned(),
                name: name.clone(),
            });
        }
        if !rows.is_empty() {
            sections.push((title.to_owned(), rows));
        }
    }
    sections
}

/// `downloads_page.filter_names_for_version`: exact embedded version match.
pub fn filter_names_for_version(names: &[String], version: &str) -> Vec<String> {
    let asset_re = regex(ASSET_RE);
    let mut out = Vec::new();
    for name in names {
        let base = name.rsplit('/').next().unwrap_or(name);
        let Some(captures) = asset_re.captures(base) else {
            continue;
        };
        let os = captures.name("os").unwrap().as_str();
        let arch = captures.name("arch").unwrap().as_str();
        let ext = captures.name("ext").unwrap().as_str();
        if captures.name("version").unwrap().as_str() == version
            && VALID_ASSETS
                .iter()
                .any(|(known_os, known_arch, known_ext)| {
                    *known_os == os && *known_arch == arch && *known_ext == ext
                })
        {
            out.push(name.clone());
        }
    }
    out
}

/// `downloads_page.smoke_rows`.
pub fn smoke_rows(results: Option<&Value>) -> Vec<(String, String)> {
    let statuses = [
        ("success", "Passed"),
        ("failure", "Failed"),
        ("cancelled", "Cancelled"),
        ("skipped", "Not run"),
    ];
    crate::release_candidate::SMOKE_JOBS
        .iter()
        .map(|(job, _target, label)| {
            let result = results
                .and_then(|value| value.get(*job))
                .and_then(|row| row.get("result"))
                .and_then(Value::as_str);
            let status = result
                .and_then(|result| {
                    statuses
                        .iter()
                        .find_map(|(key, label)| (*key == result).then_some(*label))
                })
                .unwrap_or("Not run (no result)");
            ((*label).to_owned(), status.to_owned())
        })
        .collect()
}

pub fn smoke_markdown(results: Option<&Value>) -> String {
    let rows: Vec<String> = smoke_rows(results)
        .into_iter()
        .map(|(label, status)| format!("| {label} | {status} |"))
        .collect();
    format!(
        "### Native install/chat smoke\n\n{SMOKE_SCOPE}\n\n| Packages | Smoke status |\n|---|---|\n{}",
        rows.join("\n")
    )
}

fn html_table(headers: &[&str], rows: &[Vec<String>]) -> Vec<String> {
    let head: String = headers
        .iter()
        .map(|name| format!("<th>{}</th>", html_escape(name)))
        .collect();
    let mut lines = vec![format!("<table>\n<thead><tr>{head}</tr></thead>\n<tbody>")];
    for row in rows {
        let cells: String = row.iter().map(|cell| format!("<td>{cell}</td>")).collect();
        lines.push(format!("<tr>{cells}</tr>"));
    }
    lines.push("</tbody>\n</table>".to_owned());
    lines
}

fn link(url: &str) -> String {
    format!("<a href=\"{}\">", html_escape_quote(url))
}

fn render_page_shell(title: &str, build: &str, body: &[String]) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta name=\"hermes-build\" content=\"{}\">\n<title>{}</title>\n<style>{PAGE_STYLE}</style>\n</head>\n<body>\n{}\n</body>\n</html>\n",
        html_escape_quote(build),
        html_escape(title),
        body.join("\n")
    )
}

fn smoke_html(results: Option<&Value>) -> Vec<String> {
    let rows: Vec<Vec<String>> = smoke_rows(results)
        .into_iter()
        .map(|(label, status)| vec![html_escape(&label), html_escape(&status)])
        .collect();
    let mut lines = vec![
        "<h2>Native install/chat smoke</h2>".to_owned(),
        format!("<p>{}</p>", html_escape(SMOKE_SCOPE)),
    ];
    lines.extend(html_table(&["Packages", "Smoke status"], &rows));
    lines
}

fn bundle_env_html(bundle_env: Option<&Value>) -> Result<Vec<String>> {
    let Some(bundle_env) = bundle_env else {
        return Ok(Vec::new());
    };
    let validated = validate_bundle_env(bundle_env)?;
    if validated.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Vec<String>> = validated
        .iter()
        .map(|(key, value)| {
            let rendered = match value {
                None => "Unset".to_owned(),
                Some(value) => format!(
                    "<code>{}</code>",
                    html_escape(&serde_json::to_string(value).unwrap_or_default())
                ),
            };
            vec![format!("<code>{}</code>", html_escape(key)), rendered]
        })
        .collect();
    let mut lines = vec![
        "<h2>Bundle environment</h2>".to_owned(),
        "<p>Explicit non-secret desktop bundle overrides only. Runtime values override defaults; Unset always removes the variable. String values use JSON notation.</p>".to_owned(),
    ];
    lines.extend(html_table(&["Variable", "Value / action"], &rows));
    Ok(lines)
}

const COMMIT_CLAIM_ASSETS: [(&str, &str, &str, &str); 8] = [
    (
        "Windows",
        "Universal (x64 + arm64)",
        "MSIXBUNDLE",
        r"^HermesBundled-[^-]+-win\.msixbundle$",
    ),
    (
        "Windows",
        "x86 (64-bit)",
        "MSIXBUNDLE",
        r"^HermesBundled-[^-]+-win-x64\.msixbundle$",
    ),
    (
        "Windows",
        "ARM (arm64 / aarch64)",
        "MSIXBUNDLE",
        r"^HermesBundled-[^-]+-win-arm64\.msixbundle$",
    ),
    (
        "Windows",
        "x86 (64-bit)",
        "MSIX",
        r"^HermesBundled-[^-]+-win-x64\.msix$",
    ),
    (
        "Windows",
        "ARM (arm64 / aarch64)",
        "MSIX",
        r"^HermesBundled-[^-]+-win-arm64\.msix$",
    ),
    (
        "macOS",
        "Apple Silicon (M-series)",
        "DMG",
        r"^HermesBundled-[^-]+-mac-arm64\.dmg$",
    ),
    (
        "macOS",
        "Apple Silicon (M-series)",
        "ZIP",
        r"^HermesBundled-[^-]+-mac-arm64\.zip$",
    ),
    ("Termux (Android)", "ARM64 (aarch64)", ".deb", r"^.*\.deb$"),
];

pub fn commit_claim_rows(names: &[String]) -> Vec<(String, String, String, String)> {
    let mut rows = Vec::new();
    for (platform, arch, kind, pattern) in COMMIT_CLAIM_ASSETS {
        let compiled = regex(pattern);
        let mut matched: Vec<String> = names
            .iter()
            .filter(|key| {
                let base = key.rsplit('/').next().unwrap_or(key);
                compiled.is_match(base)
            })
            .cloned()
            .collect();
        matched.sort();
        for key in matched {
            rows.push((platform.to_owned(), arch.to_owned(), kind.to_owned(), key));
        }
    }
    rows
}

#[allow(clippy::too_many_arguments)]
pub fn render_page(
    tag: &str,
    assets_by_app: &AssetsByApp,
    base_url: &str,
    incomplete_jobs: Option<&[String]>,
    run_url: Option<&str>,
    repo: &str,
    smoke_results: Option<&Value>,
    commit: Option<&str>,
    bundle_env: Option<&Value>,
    commit_files: Option<&[String]>,
    windows_autoupdate_verified: bool,
) -> Result<String> {
    let commit_page = is_commit_tag(tag);
    if !commit_page && bundle_env.is_some() {
        bail!("Only a commit build page lists bundle defaults");
    }
    let mut body: Vec<String> = Vec::new();
    if commit_page {
        let commit = commit
            .filter(|commit| regex(r"^[0-9a-f]{40}$").is_match(commit))
            .context("A commit build page needs its exact source commit")?;
        let commit_url = format!("https://github.com/{repo}/commit/{commit}");
        body.push("<h1>Hermes Desktop commit build</h1>".to_owned());
        body.push(format!(
            "<p>Commit build <code>{}</code> of {}<code>{commit}</code></a>. It updates nothing: no release, channel, feed or Store listing. Only objects this build actually staged in the bucket are listed.</p>",
            html_escape(tag),
            link(&commit_url)
        ));
    } else {
        let tag_url = format!("https://github.com/{repo}/releases/tag/{tag}");
        let channel = channel_for_release_tag(tag)?;
        body.push(format!("<h1>Hermes Desktop {channel} builds</h1>"));
        body.push(format!(
            "<p>Release {}<code>{}</code></a>. Only objects this release actually staged in the bucket are listed.</p>",
            link(&tag_url),
            html_escape(tag)
        ));
    }
    if let Some((version, _attempt)) = parse_attempt_ref(tag) {
        body.push(format!(
            "<p><strong>{}</strong></p>",
            html_escape(&format!(
                "Attempt builds are not upgrade-safe: every attempt of {version} has the same package version, so an installed attempt is not replaced by the published {version}."
            ))
        ));
    }
    if let Some(jobs) = incomplete_jobs.filter(|jobs| !jobs.is_empty()) {
        body.push(format!(
            "<p><strong>Build incomplete.</strong> Jobs not successful: {}. The channel page was not advanced.</p>",
            html_escape(&jobs.join(", "))
        ));
    }
    if commit_page && let Some(files) = commit_files {
        let rows = commit_claim_rows(files);
        if rows.is_empty() {
            body.push("<p>No downloadable artifacts were staged for this build.</p>".to_owned());
        } else {
            body.push("<h2>Downloads</h2>".to_owned());
            let table_rows: Vec<Vec<String>> = rows
                .into_iter()
                .map(|(platform, arch, kind, key)| {
                    let url = public_url_for(base_url, &key);
                    let filename = key.rsplit('/').next().unwrap_or(&key);
                    vec![
                        html_escape(&platform),
                        html_escape(&arch),
                        format!(
                            "{}{} <code>{}</code></a>",
                            link(&url),
                            html_escape(&kind),
                            html_escape(filename)
                        ),
                    ]
                })
                .collect();
            body.extend(html_table(
                &["Platform", "Architecture", "Download"],
                &table_rows,
            ));
        }
    } else {
        let sections = table_rows(assets_by_app, windows_autoupdate_verified);
        if sections.is_empty() {
            body.push("<p>No downloadable artifacts were staged for this build.</p>".to_owned());
        }
        for (title, rows) in sections {
            body.push(format!("<h2>{}</h2>", html_escape(&title)));
            let table_rows: Vec<Vec<String>> = rows
                .into_iter()
                .map(|row| {
                    let url = public_url_for(base_url, &row.name);
                    vec![
                        html_escape(&row.os),
                        html_escape(&row.arch),
                        format!("{}{}</a>", link(&url), html_escape(&row.kind)),
                    ]
                })
                .collect();
            body.extend(html_table(&["OS", "Architecture", "Download"], &table_rows));
        }
    }
    if let (Some(jobs), Some(run_url)) = (incomplete_jobs.filter(|jobs| !jobs.is_empty()), run_url)
    {
        body.push("<h2>Build diagnostics</h2>".to_owned());
        let rows: Vec<Vec<String>> = jobs
            .iter()
            .map(|job| {
                vec![
                    html_escape(job),
                    format!("{}View build run</a>", link(run_url)),
                ]
            })
            .collect();
        body.extend(html_table(&["Job", "Diagnostics"], &rows));
    }
    body.extend(smoke_html(smoke_results));
    body.extend(bundle_env_html(bundle_env)?);
    let title = if commit_page {
        "Hermes Desktop commit build".to_owned()
    } else {
        format!("Hermes Desktop {} builds", channel_for_release_tag(tag)?)
    };
    Ok(render_page_shell(&title, tag, &body))
}

/// Reviewed Windows VM proof registry bundled with the port (upstream
/// `scripts/bundles/windows_vm_proofs.json`).
pub const BUNDLED_WINDOWS_VM_PROOFS: &str =
    include_str!("../tests/fixtures/windows_vm_proofs.json");

/// Parse the bundled Windows VM proof registry; invalid JSON fails closed as `None`.
pub fn bundled_windows_vm_proofs() -> Option<Value> {
    serde_json::from_str::<Value>(BUNDLED_WINDOWS_VM_PROOFS.trim_start_matches('\u{feff}'))
        .ok()
        .filter(Value::is_object)
}

fn is_sha256(value: &str) -> bool {
    regex(r"^[a-f0-9]{64}$").is_match(value)
}

/// `msix_autoupdate.has_verified_windows_autoupdate` with an explicit proof registry seam.
pub fn has_verified_windows_autoupdate(manifest: &Value, proofs: Option<&Value>) -> bool {
    let Some(object) = manifest.as_object() else {
        return false;
    };
    let Some(tag) = object
        .get("tag")
        .and_then(Value::as_str)
        .filter(|tag| !tag.is_empty())
    else {
        return false;
    };
    if is_commit_tag(tag) {
        return false;
    }
    let Ok(channel) = channel_for_release_tag(tag) else {
        return false;
    };
    let Some(record) = object.get("windowsAutoUpdate").and_then(Value::as_object) else {
        return false;
    };
    if record.get("channel").and_then(Value::as_str) != Some(channel) {
        return false;
    }
    let Some(version) = record
        .get("version")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Some(digests) = record.get("digests").and_then(Value::as_object) else {
        return false;
    };
    let digest_keys: BTreeSet<&str> = digests.keys().map(String::as_str).collect();
    if digest_keys != BTreeSet::from(["arm64", "x64"])
        || digests
            .values()
            .any(|value| !value.as_str().is_some_and(is_sha256))
    {
        return false;
    }
    let Some(packages) = object.get("packages").and_then(Value::as_array) else {
        return false;
    };
    let mut win_by_arch: BTreeMap<&str, &Value> = BTreeMap::new();
    for row in packages {
        if let Some(row_obj) = row.as_object()
            && row_obj.get("platform").and_then(Value::as_str) == Some("windows")
            && let Some(arch) = row_obj.get("arch").and_then(Value::as_str)
        {
            win_by_arch.insert(arch, row);
        }
    }
    if win_by_arch.keys().copied().collect::<BTreeSet<_>>() != BTreeSet::from(["arm64", "x64"])
        || win_by_arch
            .values()
            .any(|row| row.get("version").and_then(Value::as_str) != Some(version))
    {
        return false;
    }
    let Some(files) = object.get("files").and_then(Value::as_array) else {
        return false;
    };
    let mut found: BTreeMap<&str, Vec<String>> =
        BTreeMap::from([("arm64", Vec::new()), ("x64", Vec::new())]);
    for item in files {
        let Some(item) = item.as_object() else {
            continue;
        };
        let Some(name) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let Some(sha) = item.get("sha256").and_then(Value::as_str) else {
            continue;
        };
        if name.starts_with("Store-") || name.starts_with("HermesLight-") || !is_sha256(sha) {
            continue;
        }
        for arch in ["x64", "arm64"] {
            if name.ends_with(&format!("-win-{arch}.msixbundle")) {
                found.get_mut(arch).unwrap().push(sha.to_owned());
            }
        }
    }
    if ["x64", "arm64"].iter().any(|arch| found[arch].len() != 1) {
        return false;
    }
    if found["x64"][0] != digests["x64"].as_str().unwrap_or("")
        || found["arm64"][0] != digests["arm64"].as_str().unwrap_or("")
    {
        return false;
    }
    let Some(registry) = proofs else {
        return false;
    };
    if registry.get("schema").and_then(Value::as_u64) != Some(1) {
        return false;
    }
    let Some(entries) = registry.get("proofs").and_then(Value::as_array) else {
        return false;
    };
    entries.iter().any(|entry| {
        let Some(entry) = entry.as_object() else {
            return false;
        };
        if entry.get("channel").and_then(Value::as_str) != Some(channel)
            || entry.get("version").and_then(Value::as_str) != Some(version)
            || entry.get("digests") != Some(&Value::Object(digests.clone()))
        {
            return false;
        }
        let Some(verified_on) = entry.get("verifiedOn").and_then(Value::as_array) else {
            return false;
        };
        let labels: Vec<&str> = verified_on
            .iter()
            .filter_map(Value::as_str)
            .filter(|label| !label.trim().is_empty())
            .collect();
        labels.iter().any(|label| label.ends_with("-x64"))
            && labels.iter().any(|label| label.ends_with("-arm64"))
    })
}

/// `downloads_page.render_channel_page_from_manifest`.
pub fn render_channel_page_from_manifest(
    manifest: &Value,
    base_url: &str,
    repo: &str,
    proofs: Option<&Value>,
) -> Result<String> {
    let object = manifest
        .as_object()
        .context("Candidate manifest top level is not an object")?;
    let tag = object
        .get("tag")
        .and_then(Value::as_str)
        .context("Candidate manifest is missing tag")?;
    let archive = object
        .get("archive")
        .and_then(Value::as_str)
        .context("Candidate manifest is missing archive")?;
    let version = release_version(tag).with_context(|| format!("Not a release tag: {tag:?}"))?;
    let names: Vec<String> = object
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("path").and_then(Value::as_str))
        .map(|path| staging_key_for(archive, path))
        .collect();
    let names = filter_names_for_version(&names, &version);
    let assets = parse_assets(&names);
    if table_rows(&assets, false).is_empty() {
        bail!("No downloadable desktop artifacts in candidate manifest for {tag}");
    }
    let verified = has_verified_windows_autoupdate(manifest, proofs);
    render_page(
        tag,
        &assets,
        base_url,
        None,
        None,
        repo,
        manifest.get("smoke_results"),
        None,
        None,
        None,
        verified,
    )
}

/// `downloads_page.recorded_build`.
pub fn recorded_build(page: Option<&str>) -> Option<String> {
    let capture = regex(r#"<meta name="hermes-build" content="([^"]*)""#)
        .captures(page?)
        .map(|captures| captures[1].to_owned())?;
    (!capture.is_empty()).then_some(capture)
}

/// `downloads_page.supersedes`.
pub fn supersedes(existing_page: Option<&str>, tag: &str) -> Result<bool> {
    let recorded = recorded_build(existing_page);
    let Some(recorded) = recorded else {
        return Ok(true);
    };
    let recorded_stamp = published_canary_timestamp(&recorded);
    let tag_stamp = canary_timestamp(tag);
    if recorded_stamp.is_some() != tag_stamp.is_some() {
        return Ok(false);
    }
    if let (Some(recorded_stamp), Some(tag_stamp)) = (recorded_stamp, tag_stamp) {
        return Ok(recorded_stamp <= tag_stamp);
    }
    Ok(compare_release_versions(
        recorded.trim_start_matches('v'),
        tag.trim_start_matches('v'),
    )
    .map(|ordering| ordering != std::cmp::Ordering::Greater)
    .unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_doc(root: &Path, relative: &str, content: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn llms_index_and_full_match_curation_and_absorption_rules() {
        let temporary = tempdir().unwrap();
        let docs = temporary.path().join("docs");
        write_doc(
            &docs,
            "getting-started/installation.md",
            "---\ntitle: Installation Guide\ndescription: Install Hermes\n---\n# Ignored\nBody.\n",
        );
        write_doc(
            &docs,
            "uncurated/topic.mdx",
            "import Tabs from '@theme/Tabs';\n# Uncurated Topic\nSome prose.\n",
        );
        write_doc(
            &docs,
            "user-guide/skills/bundled/foo.md",
            "# Skill Page\nShould be excluded.\n",
        );
        write_doc(&docs, "index.mdx", "---\ntitle: Home\n---\n# Home\n");
        let index = render_llms_index(&docs, "https://example.com/docs").unwrap();
        assert!(index.starts_with("# Hermes Agent\n\n> The self-improving AI agent"));
        assert!(index.contains("## Getting Started"));
        assert!(index.contains("- [Installation](https://example.com/docs/getting-started/installation): Install Hermes"));
        assert!(index.contains("## More"));
        assert!(index.contains("- [Uncurated Topic](https://example.com/docs/uncurated/topic)"));
        assert!(!index.contains("user-guide/skills/bundled"));
        assert!(!index.contains("](https://example.com/docs)\n"));
        assert!(index.ends_with('\n') && !index.ends_with("\n\n"));

        let full = render_llms_full(&docs, "website/docs").unwrap();
        assert!(full.starts_with("# Hermes Agent — Full Documentation\n"));
        assert!(full.contains("<!-- source: website/docs/getting-started/installation.md -->"));
        assert!(full.contains("# Installation Guide\n\n# Ignored\nBody."));
        assert!(full.contains("# Uncurated Topic\n\n# Uncurated Topic\nSome prose."));
        assert!(!full.contains("import Tabs"));
        assert!(!full.contains("Skill Page"));
        assert!(full.ends_with('\n'));

        let output = temporary.path().join("static");
        let (index_len, full_len) =
            write_llms_files(&docs, &output, "https://example.com/docs", "website/docs").unwrap();
        assert_eq!(index_len, index.len());
        assert_eq!(full_len, full.len());
        assert!(output.join("llms.txt").is_file());
        assert!(output.join("llms-full.txt").is_file());
    }

    #[test]
    fn doc_link_checker_detects_and_fixes_route_links() {
        let temporary = tempdir().unwrap();
        let docs = temporary.path().join("docs");
        write_doc(
            &docs,
            "guides/start.md",
            "---\ntitle: Start\n---\nSee [Install](../getting-started/install.md) and [bad](/docs/getting-started/install#anchor).\n```\n[ignored](/not/a/route)\n```\n`[inline](/not/a/route)`\n[external](https://example.com) [skills](/skills)\n",
        );
        write_doc(&docs, "guides/zzz-missing.md", "[missing](/docs/nope)\n");
        write_doc(&docs, "getting-started/install.md", "# Install\n");
        write_doc(
            &docs,
            "user-guide/skills/bundled/gen.md",
            "[route](/getting-started/install)\n",
        );
        let report = check_doc_links(&docs, false, false).unwrap();
        assert_eq!(report.route_style.len(), 1, "{report:?}");
        assert_eq!(report.unresolved.len(), 1, "{report:?}");
        assert_eq!(report.rewritten_files, 0);
        let report = check_doc_links(&docs, true, false).unwrap();
        assert_eq!(report.rewritten_files, 1);
        let text = fs::read_to_string(docs.join("guides/start.md")).unwrap();
        assert!(
            text.contains("[bad](../getting-started/install.md#anchor)"),
            "{text}"
        );
        let report = check_doc_links(&docs, false, false).unwrap();
        assert!(report.route_style.is_empty(), "{report:?}");
        assert_eq!(report.unresolved.len(), 1);
        let report = check_doc_links(&docs, false, true).unwrap();
        assert_eq!(report.route_style.len(), 1);
        assert!(report.unresolved.len() == 1);
    }

    #[test]
    fn downloads_asset_tables_and_html_render_edges() {
        let names: Vec<String> = vec![
            "releases/tag/v1.0.0/HermesBundled-1.0.0-mac-arm64.dmg".to_owned(),
            "releases/tag/v1.0.0/HermesBundled-1.0.0-win-x64.msix".to_owned(),
            "releases/tag/v1.0.0/HermesBundled-1.0.0-win-x64.msixbundle".to_owned(),
            "releases/tag/v1.0.0/HermesLight-1.0.0-linux-x86_64.AppImage".to_owned(),
            "releases/tag/v1.0.0/HermesLight-1.0.0-linux-arm64.AppImage".to_owned(),
            "releases/tag/v1.0.0/HermesBundled-2.0.0-mac-arm64.dmg".to_owned(),
            "releases/tag/v1.0.0/Store-Hermes.msixbundle".to_owned(),
        ];
        let filtered = filter_names_for_version(&names, "1.0.0");
        assert_eq!(filtered.len(), 5);
        let assets = parse_assets(&filtered);
        assert!(assets["HermesBundled"].contains_key("win/x64"));
        assert_eq!(assets["HermesBundled"]["win/x64"].1, "msixbundle");
        let sections = table_rows(&assets, true);
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].0, "Hermes Desktop");
        assert_eq!(sections[0].1[0].kind, "DMG");
        assert_eq!(sections[0].1[1].kind, "MSIXBUNDLE (automatic updates)");
        assert_eq!(sections[1].1[0].arch, "x86 (64-bit)");
        assert_eq!(sections[1].1[1].arch, "ARM (arm64 / aarch64)");

        let smoke = json!({
            "smoke-darwin-arm64": {"result": "success"},
            "smoke-win32-x64": {"result": "failure"}
        });
        let rows = smoke_rows(Some(&smoke));
        assert_eq!(rows[0].1, "Passed");
        assert_eq!(rows[1].1, "Not run (no result)");
        assert_eq!(rows[2].1, "Failed");
        assert!(smoke_markdown(Some(&smoke)).contains("| macOS DMG + ZIP (arm64) | Passed |"));

        let mut manifest = json!({
            "schema": 2,
            "tag": "v1.0.0",
            "commit": "abcdef1234567890abcdef1234567890abcdef12",
            "archive": "v1.0.0",
            "packages": [],
            "files": [
                {"path": "HermesBundled-1.0.0-mac-arm64.dmg"},
                {"path": "HermesBundled-1.0.0-win-x64.msixbundle"}
            ],
            "smoke_results": smoke.clone()
        });
        let html = render_channel_page_from_manifest(
            &manifest,
            "https://cdn.example.com",
            DEFAULT_REPO,
            None,
        )
        .unwrap();
        assert!(html.contains("<h1>Hermes Desktop stable builds</h1>"));
        assert!(html.contains("hermes-build\" content=\"v1.0.0\""));
        assert!(html.contains(
            "https://cdn.example.com/releases/tag/v1.0.0/HermesBundled-1.0.0-mac-arm64.dmg"
        ));
        assert!(html.contains("Native install/chat smoke"));
        assert!(supersedes(Some(&html), "v1.0.0").unwrap());
        assert!(!supersedes(Some(&html), "v0.9.0").unwrap());
        assert!(!supersedes(Some(&html), "canary.20260101T000000Z-v1.0.0").unwrap());
        assert!(supersedes(None, "canary.20260101T000000Z-v1.0.0").unwrap());
        // commit pages require exact commit and list only staged objects
        manifest["tag"] = json!("commit.20260101T000000Z-v1.0.0");
        let html = render_channel_page_from_manifest(
            &manifest,
            "https://cdn.example.com",
            DEFAULT_REPO,
            None,
        );
        assert!(html.is_err());
        let commit_html = render_page(
            "commit.20260101T000000Z-v1.0.0",
            &AssetsByApp::new(),
            "https://cdn.example.com",
            Some(&["build".to_owned()]),
            Some("https://github.com/run/1"),
            DEFAULT_REPO,
            Some(&smoke),
            Some("abcdef1234567890abcdef1234567890abcdef12"),
            Some(&json!({"HERMES_HOME": "/x", "HERMES_DATA_DIR_SUFFIX": null})),
            Some(&["releases/commit/x/HermesBundled-1.0.0-win.msixbundle".to_owned()]),
            false,
        )
        .unwrap();
        assert!(commit_html.contains("Hermes Desktop commit build"));
        assert!(commit_html.contains("Bundle environment"));
        assert!(commit_html.contains("Build incomplete"));
        assert!(commit_html.contains("View build run"));
        assert!(commit_html.contains("HermesBundled-1.0.0-win.msixbundle"));
        assert!(
            render_page(
                "v1.0.0",
                &assets,
                "https://cdn.example.com",
                None,
                None,
                DEFAULT_REPO,
                None,
                None,
                Some(&json!({"HERMES_HOME": "/x"})),
                None,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn doc_link_checker_scans_zh_mirror_and_rewrites_virtual_relative_links() {
        let temporary = tempdir().unwrap();
        let website = temporary.path().join("website");
        let docs = website.join("docs");
        write_doc(&docs, "getting-started/install.md", "# Install\n");
        let mirror = website
            .join("i18n")
            .join("zh-Hans")
            .join("docusaurus-plugin-content-docs")
            .join("current");
        write_doc(
            &mirror,
            "guides/start.md",
            "参见 [安装](/docs/getting-started/install#anchor)。\n",
        );
        assert_eq!(default_zh_mirror(&docs).unwrap(), mirror);
        let report = check_doc_links(&docs, false, false).unwrap();
        assert_eq!(report.route_style.len(), 1, "{report:?}");
        assert!(report.unresolved.is_empty());
        assert!(
            report.route_style[0].starts_with("i18n/zh-Hans/"),
            "{report:?}"
        );
        // EN-only scan ignores the mirror tree.
        let en_only = check_doc_links_with_mirror(&docs, None, false, false).unwrap();
        assert!(en_only.route_style.is_empty());
        // Fix rewrites the mirror link as if the EN target sat in the mirror tree.
        let fixed = check_doc_links(&docs, true, false).unwrap();
        assert_eq!(fixed.rewritten_files, 1);
        let text = fs::read_to_string(mirror.join("guides/start.md")).unwrap();
        assert!(
            text.contains("[安装](../getting-started/install.md#anchor)"),
            "{text}"
        );
        assert!(
            check_doc_links(&docs, false, false)
                .unwrap()
                .route_style
                .is_empty()
        );
        // Explicit mirror path with unresolved target reports mirror-relative location.
        write_doc(&mirror, "guides/bad.md", "see [gone](/no/such/page)\n");
        let unresolved = check_doc_links(&docs, false, false).unwrap();
        assert_eq!(unresolved.unresolved.len(), 1);
        assert!(unresolved.unresolved[0].contains("i18n/zh-Hans/"));
    }

    #[test]
    fn bundled_windows_vm_proofs_match_registry_shape_and_validation() {
        let proofs = bundled_windows_vm_proofs().expect("bundled proofs parse");
        assert_eq!(proofs["schema"], 1);
        assert_eq!(proofs["proofs"].as_array().unwrap().len(), 2);
        assert_eq!(proofs["proofs"][0]["version"], "26.1130.23.2922");
        let manifest = json!({
            "tag": "canary.20261201T000000Z-v1.0.0",
            "files": [
                {"path": "Hermes-26.1130.23.2922-win-x64.msixbundle", "sha256": "644d6ebe869413580b0a9647068a2b29f4d0691dd967431d36ed2ffc9b1cf374"},
                {"path": "Hermes-26.1130.23.2922-win-arm64.msixbundle", "sha256": "6898d0cfe854ec5920d5b12473c619309e4a02a27492c3765e16217d304fa180"}
            ],
            "packages": [
                {"platform": "windows", "arch": "x64", "version": "26.1130.23.2922"},
                {"platform": "windows", "arch": "arm64", "version": "26.1130.23.2922"}
            ],
            "windowsAutoUpdate": {
                "channel": "canary",
                "version": "26.1130.23.2922",
                "digests": {
                    "x64": "644d6ebe869413580b0a9647068a2b29f4d0691dd967431d36ed2ffc9b1cf374",
                    "arm64": "6898d0cfe854ec5920d5b12473c619309e4a02a27492c3765e16217d304fa180"
                }
            }
        });
        assert!(has_verified_windows_autoupdate(&manifest, Some(&proofs)));
        let mut wrong = manifest.clone();
        wrong["files"][0]["sha256"] = json!("c".repeat(64));
        assert!(!has_verified_windows_autoupdate(&wrong, Some(&proofs)));
        assert!(!has_verified_windows_autoupdate(&manifest, None));
    }

    #[test]
    fn windows_autoupdate_requires_receipt_digests_and_both_vm_proof_arches() {
        let tag = "v1.0.0";
        let files = vec![
            json!({"path": "Hermes-1.0.0-win-x64.msixbundle", "sha256": "a".repeat(64)}),
            json!({"path": "Hermes-1.0.0-win-arm64.msixbundle", "sha256": "b".repeat(64)}),
        ];
        let manifest = json!({
            "tag": tag,
            "files": files,
            "packages": [
                {"platform": "windows", "arch": "x64", "version": "1.0.0.0"},
                {"platform": "windows", "arch": "arm64", "version": "1.0.0.0"}
            ],
            "windowsAutoUpdate": {
                "channel": "stable",
                "version": "1.0.0.0",
                "digests": {"x64": "a".repeat(64), "arm64": "b".repeat(64)}
            }
        });
        let proofs = json!({
            "schema": 1,
            "proofs": [{
                "channel": "stable",
                "version": "1.0.0.0",
                "digests": {"x64": "a".repeat(64), "arm64": "b".repeat(64)},
                "verifiedOn": ["windows-11-x64", "windows-11-arm64"]
            }]
        });
        assert!(has_verified_windows_autoupdate(&manifest, Some(&proofs)));
        assert!(!has_verified_windows_autoupdate(&manifest, None));
        let mut missing_arch = proofs.clone();
        missing_arch["proofs"][0]["verifiedOn"] = json!(["windows-11-x64"]);
        assert!(!has_verified_windows_autoupdate(
            &manifest,
            Some(&missing_arch)
        ));
        let mut bad_digest = manifest.clone();
        bad_digest["files"][0]["sha256"] = json!("c".repeat(64));
        assert!(!has_verified_windows_autoupdate(&bad_digest, Some(&proofs)));
    }
}
