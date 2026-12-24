//! User skill locks enforced on agent write paths.
//!
//! Ports upstream `tools/skill_lock.py`: `hermes curator lock <skill>` records `locked: true`
//! in `skills/.usage.json`; while locked the agent may not change the skill through
//! `skill_manage`, file paths, or terminal commands. A damaged sidecar fails closed (every skill
//! in the profile is judged locked). Reads and the user's own edits are unaffected.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::skill_usage;

pub const RECORD_REFUSAL: &str = "skills/.usage.json holds the user's skill locks, so the agent cannot change it while any skill is locked.";
pub const UNREADABLE_RECORD_REFUSAL: &str = "skills/.usage.json holds the user's skill locks but cannot be read right now ({detail}), so the agent cannot tell which skills are locked and refuses to change any of them. Don't retry or work around it (no copying a skill under another name); tell the user their lock record is damaged — repairing or deleting that file restores the guards.";
pub const UNLOCK_REFUSAL: &str = "Only the user can unlock a skill. Ask them to run `hermes curator unlock <skill>` themselves or use the lock switch in Desktop.";

const WRITES_EVERY_OPERAND: &[&str] = &[
    "rm", "rmdir", "unlink", "truncate", "shred", "touch", "chmod", "chown", "chgrp", "chattr",
    "setfacl", "mkdir", "mv", "patch", "dos2unix", "unix2dos", "xattr", "ed", "ex", "vi", "vim",
    "nvim", "nano", "emacs",
];
const WRITES_LAST_OPERAND: &[&str] = &["cp", "install", "ln", "rsync", "scp"];
const RECURSIVE: &[&str] = &[
    "rm", "mv", "chmod", "chown", "chgrp", "chattr", "setfacl", "rsync", "find",
];
const INPLACE_EDITORS: &[&str] = &["sed", "perl", "ruby"];
const GIT_MUTATIONS: &[&str] = &[
    "add",
    "am",
    "apply",
    "checkout",
    "clean",
    "commit",
    "merge",
    "mv",
    "pull",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
    "cherry-pick",
];
const WRAPPERS: &[&str] = &[
    "sudo", "env", "command", "builtin", "exec", "nohup", "setsid", "time", "nice", "xargs",
];
const WRAPPER_OPTIONS_WITH_ARG: &[&str] = &[
    "-u",
    "-g",
    "-h",
    "-p",
    "-r",
    "-t",
    "-T",
    "-U",
    "--user",
    "--group",
    "--host",
    "--prompt",
    "--role",
    "--type",
    "--other-user",
];
const XARGS_OPTIONS_WITH_ARG: &[&str] = &["-n", "-I", "-L", "-P", "-d", "-E", "-s", "-a"];

pub fn skill_refusal(name: &str) -> String {
    format!(
        "Skill '{name}' is locked by the user, so the agent cannot change it: skill_manage, write_file, patch and terminal all refuse. Don't retry or work around it (no copying it under another name); tell the user what you would change. They can unlock it with `hermes curator unlock {name}` or the lock switch in Desktop."
    )
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }
    let absolute = absolute(path);
    if let Some(parent) = absolute.parent()
        && let Ok(canonical) = fs::canonicalize(parent)
        && let Some(name) = absolute.file_name()
    {
        return canonical.join(name);
    }
    normalize_lexical(&absolute)
}

fn inside(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

fn local_roots(profile: &Path) -> Vec<PathBuf> {
    let config = hermes_config::skills::read_skills_config(profile);
    let mut roots = vec![profile.join("skills")];
    if let Some(create) = hermes_config::skills::create_dir(profile, &config) {
        roots.push(create);
    }
    roots
}

fn skills_roots(profile: &Path) -> Vec<PathBuf> {
    let config = hermes_config::skills::read_skills_config(profile);
    hermes_config::skills::skill_roots(profile, &config)
        .into_iter()
        .map(|root| resolve_path(&root.path))
        .collect()
}

fn all_skill_dirs(profile: &Path) -> Vec<(String, PathBuf)> {
    let config = hermes_config::skills::read_skills_config(profile);
    let mut roots = local_roots(profile);
    roots.extend(hermes_config::skills::project_skill_dirs(profile, &config));
    roots.extend(hermes_config::skills::external_dirs(profile, &config));
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for root in roots {
        let mut stack = vec![(root, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 8 {
                continue;
            }
            let skill_md = dir.join("SKILL.md");
            if let Ok(metadata) = fs::symlink_metadata(&skill_md)
                && metadata.is_file()
                && !metadata.is_symlink()
                && let Some(name) = dir.file_name().and_then(|name| name.to_str())
            {
                found
                    .entry(name.to_owned())
                    .or_insert_with(|| resolve_path(&dir));
                continue;
            }
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    || matches!(name.as_str(), "node_modules" | "__pycache__" | "venv")
                {
                    continue;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() && !kind.is_symlink() {
                    stack.push((entry.path(), depth + 1));
                }
            }
        }
    }
    found.into_iter().collect()
}

pub fn is_locked_skill(profile: &Path, name: &str, locked_names: Option<&[String]>) -> bool {
    let names: Vec<String> = match locked_names {
        Some(names) => names.to_vec(),
        None => skill_usage::locked_skill_names(profile, false).unwrap_or_default(),
    };
    if names.is_empty() {
        return false;
    }
    let base = Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(name);
    if names.iter().any(|locked| locked == name || locked == base) {
        return true;
    }
    skill_usage::find_local_skill_dir(profile, name)
        .or_else(|| skill_usage::find_external_skill_dir(profile, name))
        .and_then(|dir| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .is_some_and(|dir_name| names.iter().any(|locked| locked == &dir_name))
}

struct GuardState {
    locked: Vec<(String, PathBuf)>,
    record: PathBuf,
    unreadable: Option<String>,
}

fn guard_state(profile: &Path) -> GuardState {
    let record = resolve_path(&skill_usage::usage_path(profile));
    match skill_usage::locked_skill_names(profile, true) {
        Ok(names) => {
            let locked = all_skill_dirs(profile)
                .into_iter()
                .filter(|(name, _)| names.iter().any(|locked| locked == name))
                .collect();
            GuardState {
                locked,
                record,
                unreadable: None,
            }
        }
        Err(detail) => GuardState {
            locked: all_skill_dirs(profile),
            record,
            unreadable: Some(detail),
        },
    }
}

fn hit(state: &GuardState, profile: &Path, path: &Path, ancestor: Option<&str>) -> Option<String> {
    let real = resolve_path(path);
    if real == state.record
        || (ancestor == Some("any") && real.parent().is_some() && inside(&state.record, &real))
    {
        return Some(RECORD_REFUSAL.to_owned());
    }
    for (name, root) in &state.locked {
        if inside(&real, root) {
            return Some(skill_refusal(name));
        }
        if ancestor.is_some()
            && real.parent().is_some()
            && inside(root, &real)
            && (ancestor == Some("any")
                || skills_roots(profile).iter().any(|base| inside(&real, base)))
        {
            return Some(skill_refusal(name));
        }
    }
    None
}

/// Path guard for file tools: refusal text when any path lands in a locked skill or the lock
/// record. A damaged record treats every skill in the profile as locked.
pub fn path_refusal(profile: &Path, paths: &[PathBuf]) -> Option<String> {
    let state = guard_state(profile);
    if state.unreadable.is_none() && state.locked.is_empty() {
        return None;
    }
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        if let Some(reason) = hit(&state, profile, path, None) {
            return Some(match &state.unreadable {
                Some(detail) => UNREADABLE_RECORD_REFUSAL.replace("{detail}", detail),
                None => reason,
            });
        }
    }
    None
}

// ── Shell command guard ─────────────────────────────────────────────────────────────────────

fn shell_env() -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        env.insert(
            "HOME".into(),
            PathBuf::from(home).to_string_lossy().into_owned(),
        );
    }
    env
}

fn expand_vars(word: &str, env: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let (name, consumed) = match chars.get(index + 1) {
            Some('{') => match chars[index + 2..].iter().position(|ch| *ch == '}') {
                Some(offset) => (
                    chars[index + 2..index + 2 + offset]
                        .iter()
                        .collect::<String>(),
                    offset + 3,
                ),
                None => (String::new(), 0),
            },
            Some(ch) if ch.is_ascii_alphabetic() || *ch == '_' => {
                let mut end = index + 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                (chars[index + 1..end].iter().collect(), end - index)
            }
            _ => (String::new(), 0),
        };
        if consumed == 0 {
            out.push('$');
            index += 1;
            continue;
        }
        if let Some(value) = env.get(&name) {
            out.push_str(value);
        } else {
            out.extend(chars[index..index + consumed].iter());
        }
        index += consumed;
    }
    out
}

fn glob_component_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let mut dp = vec![vec![false; n.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=n.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                ch => ch == n[j - 1] && dp[i - 1][j - 1],
            };
        }
    }
    dp[p.len()][n.len()]
}

fn glob_expand(path: &Path) -> Vec<PathBuf> {
    let raw = path.to_string_lossy().into_owned();
    if !raw.contains(['*', '?']) {
        return vec![path.to_path_buf()];
    }
    let mut current = vec![PathBuf::new()];
    for component in path.components() {
        match component {
            Component::RootDir => {
                for base in &mut current {
                    base.push(Component::RootDir.as_os_str());
                }
            }
            Component::Prefix(prefix) => {
                for base in &mut current {
                    base.push(prefix.as_os_str());
                }
            }
            Component::Normal(part) => {
                let part = part.to_string_lossy().into_owned();
                let mut next = Vec::new();
                if part.contains(['*', '?']) && !part.starts_with('.') {
                    for base in &current {
                        let Ok(entries) = fs::read_dir(base) else {
                            continue;
                        };
                        for entry in entries.flatten() {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            if glob_component_match(&part, &name) {
                                next.push(base.join(name));
                            }
                        }
                    }
                } else {
                    for base in &current {
                        next.push(base.join(&part));
                    }
                }
                current = next;
                if current.is_empty() || current.len() > 512 {
                    break;
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                for base in &mut current {
                    base.pop();
                }
            }
        }
    }
    current
}

fn expand_word(word: &str, cwd: &str, env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut expanded = expand_vars(word, env);
    if (expanded == "~" || expanded.starts_with("~/"))
        && let Some(home) = env.get("HOME")
    {
        expanded = format!("{home}{}", &expanded[1..]);
    }
    let raw = PathBuf::from(&expanded);
    let joined = if raw.is_absolute() {
        raw
    } else {
        PathBuf::from(cwd).join(raw)
    };
    let normalized = normalize_lexical(&absolute(&joined));
    glob_expand(&normalized)
}

fn windows_backslash_literal(next: char, quoted: bool) -> bool {
    if !cfg!(windows) {
        return false;
    }
    if quoted {
        !matches!(next, '"' | '\\')
    } else {
        !(next.is_whitespace()
            || matches!(
                next,
                '\'' | '"' | ';' | '(' | ')' | '|' | '&' | '<' | '>' | '#' | '$' | '\\'
            ))
    }
}

fn tokenize(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = command.chars().collect();
    let mut index = 0;
    let mut quote: Option<char> = None;
    let push = |current: &mut String, tokens: &mut Vec<String>| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };
    while index < chars.len() {
        let ch = chars[index];
        if let Some(mark) = quote {
            if ch == mark {
                quote = None;
            } else if ch == '\\' && mark == '"' && index + 1 < chars.len() {
                let next = chars[index + 1];
                if windows_backslash_literal(next, true) {
                    current.push('\\');
                } else {
                    index += 1;
                    current.push(next);
                }
            } else {
                current.push(ch);
            }
            index += 1;
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '\\' if index + 1 < chars.len() => {
                let next = chars[index + 1];
                if windows_backslash_literal(next, false) {
                    current.push('\\');
                } else {
                    index += 1;
                    current.push(next);
                }
            }
            '#' if current.is_empty() => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                continue;
            }
            '\n' => {
                push(&mut current, &mut tokens);
                tokens.push(";".into());
            }
            ';' | '(' | ')' => {
                push(&mut current, &mut tokens);
                tokens.push(ch.to_string());
            }
            '&' => {
                push(&mut current, &mut tokens);
                if chars.get(index + 1) == Some(&'&') {
                    tokens.push("&&".into());
                    index += 1;
                } else {
                    tokens.push("&".into());
                }
            }
            '|' => {
                push(&mut current, &mut tokens);
                if chars.get(index + 1) == Some(&'|') {
                    tokens.push("||".into());
                    index += 1;
                } else {
                    tokens.push("|".into());
                }
            }
            '<' | '>' => {
                let fd_only = !current.is_empty() && current.chars().all(|c| c.is_ascii_digit());
                if fd_only {
                    current.clear();
                } else {
                    push(&mut current, &mut tokens);
                }
                let double = chars.get(index + 1) == Some(&ch);
                if double {
                    tokens.push(format!("{ch}{ch}"));
                    index += 1;
                } else {
                    tokens.push(ch.to_string());
                }
            }
            c if c.is_whitespace() => {
                push(&mut current, &mut tokens);
            }
            c => current.push(c),
        }
        index += 1;
    }
    push(&mut current, &mut tokens);
    tokens
}

fn is_separator(token: &str) -> bool {
    matches!(token, ";" | "&&" | "||" | "|" | "&" | "(" | ")")
}

struct Segment {
    argv: Vec<String>,
    redirects: Vec<String>,
    separator: String,
}

fn segments(tokens: &[String]) -> Vec<Segment> {
    let mut out = Vec::new();
    let mut argv = Vec::new();
    let mut redirects = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if matches!(token.as_str(), ">" | ">>")
            && let Some(target) = tokens.get(index + 1)
        {
            if !target.starts_with('&') && target != "/dev/null" {
                redirects.push(target.clone());
            }
            index += 2;
            continue;
        }
        if matches!(token.as_str(), "<" | "<<" | "<<<") {
            index += 2;
            continue;
        }
        if token.starts_with("2>") || token.starts_with("1>") {
            let target = token[2..].to_string();
            if !target.is_empty() && !target.starts_with('&') {
                redirects.push(target);
            }
            index += 1;
            continue;
        }
        if is_separator(token) {
            out.push(Segment {
                argv: std::mem::take(&mut argv),
                redirects: std::mem::take(&mut redirects),
                separator: token.clone(),
            });
            index += 1;
            continue;
        }
        argv.push(token.clone());
        index += 1;
    }
    out.push(Segment {
        argv,
        redirects,
        separator: String::new(),
    });
    out
}

struct Scope<'a> {
    profile: &'a Path,
    state: &'a GuardState,
    cwd: String,
    env: BTreeMap<String, String>,
    depth: usize,
}

impl<'a> Scope<'a> {
    fn hit_word(&self, word: &str, ancestor: Option<&str>) -> Option<String> {
        for path in expand_word(word, &self.cwd, &self.env) {
            if let Some(reason) = hit(self.state, self.profile, &path, ancestor) {
                return Some(reason);
            }
        }
        None
    }

    fn first_hit(&self, words: &[String], ancestor: Option<&str>) -> Option<String> {
        words.iter().find_map(|word| self.hit_word(word, ancestor))
    }
}

fn strip_wrappers(mut argv: Vec<String>) -> Vec<String> {
    loop {
        if argv.is_empty() {
            return argv;
        }
        if argv[0].contains('=')
            && !argv[0].starts_with('-')
            && argv[0].split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
            })
        {
            argv.remove(0);
            continue;
        }
        let head = Path::new(&argv[0])
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_owned();
        if !WRAPPERS.contains(&head.as_str()) {
            return argv;
        }
        argv.remove(0);
        let takes_value: &[&str] = if head == "xargs" {
            XARGS_OPTIONS_WITH_ARG
        } else {
            WRAPPER_OPTIONS_WITH_ARG
        };
        while argv.first().is_some_and(|arg| arg.starts_with('-')) {
            if takes_value.contains(&argv[0].as_str()) && argv.len() > 1 {
                argv.drain(0..2);
            } else {
                argv.remove(0);
            }
        }
    }
}

fn operands(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| !arg.is_empty() && !arg.starts_with('-'))
        .cloned()
        .collect()
}

fn target_directory(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut rest: Vec<String> = args.to_vec();
    let mut target = None;
    let mut index = 0;
    while index < rest.len() {
        let arg = &rest[index];
        if let Some(value) = arg.strip_prefix("--target-directory=") {
            target = Some(value.to_owned());
            rest.remove(index);
            break;
        }
        if (arg == "-t" || arg == "--target-directory") && index + 1 < rest.len() {
            target = Some(rest[index + 1].clone());
            rest.drain(index..=index + 1);
            break;
        }
        if arg.starts_with("-t") && arg.len() > 2 && !arg.starts_with("--") {
            target = Some(arg[2..].to_owned());
            rest.remove(index);
            break;
        }
        index += 1;
    }
    (target, rest)
}

fn check_unlock(verb: &str, args: &[String]) -> Option<String> {
    if (verb == "hermes"
        || (verb.starts_with("python") && args.iter().any(|arg| arg.contains("hermes_cli.main"))))
        && let Some(curator) = args.iter().position(|arg| arg == "curator")
        && args[curator..].iter().any(|arg| arg == "unlock")
    {
        return Some(UNLOCK_REFUSAL.to_owned());
    }
    None
}

fn check_file_verbs(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    if verb == "tee" {
        return scope.first_hit(&operands(args), None);
    }
    if WRITES_EVERY_OPERAND.contains(&verb) {
        let ancestor = RECURSIVE.contains(&verb).then_some("any");
        return scope.first_hit(&operands(args), ancestor);
    }
    if !WRITES_LAST_OPERAND.contains(&verb) {
        return None;
    }
    let (target, rest) = target_directory(args);
    let args_operands = operands(&rest);
    let dest = target.or_else(|| args_operands.last().cloned());
    let dest = dest?;
    let merges = verb == "rsync"
        || rest.iter().any(|arg| {
            arg == "--recursive"
                || arg == "--archive"
                || (arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg[1..]
                        .chars()
                        .any(|ch| ch == 'r' || ch == 'R' || ch == 'a'))
        });
    scope.hit_word(&dest, merges.then_some("skills"))
}

fn check_inplace(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    if !INPLACE_EDITORS.contains(&verb) {
        return None;
    }
    let in_place = args.iter().any(|arg| {
        arg.starts_with("--in-place")
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg[1..].chars().any(|ch| ch == 'i'))
    });
    in_place
        .then(|| scope.first_hit(&operands(args), None))
        .flatten()
}

fn check_git(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    if verb != "git" {
        return None;
    }
    let mut where_dir = scope.cwd.clone();
    let mut rest = args.to_vec();
    while rest.first().is_some_and(|arg| arg.starts_with('-')) {
        let flag = rest.remove(0);
        if flag == "-C" && !rest.is_empty() {
            let value = rest.remove(0);
            if let Some(path) = expand_word(&value, &scope.cwd, &scope.env)
                .into_iter()
                .next()
            {
                where_dir = path.to_string_lossy().into_owned();
            }
        } else if matches!(flag.as_str(), "-c" | "--git-dir" | "--work-tree") && !rest.is_empty() {
            rest.remove(0);
        }
    }
    if rest
        .first()
        .is_some_and(|sub| GIT_MUTATIONS.contains(&sub.as_str()))
    {
        return hit(
            scope.state,
            scope.profile,
            Path::new(&where_dir),
            Some("any"),
        );
    }
    None
}

fn check_extract(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    if !matches!(verb, "tar" | "unzip" | "bsdtar") {
        return None;
    }
    let mut dest = scope.cwd.clone();
    let mut index = 0;
    while index + 1 < args.len() {
        if matches!(args[index].as_str(), "-C" | "--directory" | "-d")
            && let Some(path) = expand_word(&args[index + 1], &scope.cwd, &scope.env)
                .into_iter()
                .next()
        {
            dest = path.to_string_lossy().into_owned();
        }
        index += 1;
    }
    let bundled = args
        .first()
        .is_some_and(|arg| !arg.starts_with('-') && arg.contains('x'));
    let extracting = verb == "unzip"
        || bundled
        || args.iter().any(|arg| {
            arg == "--extract"
                || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('x'))
        });
    extracting
        .then(|| hit(scope.state, scope.profile, Path::new(&dest), Some("skills")))
        .flatten()
}

fn check_interpreter(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    let base = Path::new(verb)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(verb);
    let is_interp = base.starts_with("python")
        || matches!(
            base,
            "node"
                | "nodejs"
                | "deno"
                | "bun"
                | "ruby"
                | "perl"
                | "php"
                | "bash"
                | "sh"
                | "zsh"
                | "dash"
                | "ksh"
                | "pwsh"
                | "powershell"
        );
    if !is_interp {
        return None;
    }
    let mut index = 0;
    while index + 1 < args.len() {
        let flag = &args[index];
        if matches!(
            flag.as_str(),
            "-c" | "-e" | "-E" | "--eval" | "-Command" | "-r"
        ) {
            let code = &args[index + 1];
            if matches!(base, "bash" | "sh" | "zsh" | "dash" | "ksh") && scope.depth < 3 {
                if let Some(reason) = command_refusal_inner(
                    scope.profile,
                    scope.state,
                    code,
                    &scope.cwd,
                    scope.depth + 1,
                    &scope.env,
                ) {
                    return Some(reason);
                }
            } else if let Some(reason) = code_refusal(scope, code) {
                return Some(reason);
            }
        }
        index += 1;
    }
    None
}

fn find_exec_commands(args: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut group: Option<Vec<String>> = None;
    for arg in args {
        if matches!(arg.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
            group = Some(Vec::new());
        } else if let Some(current) = group.as_mut() {
            if arg == ";" || arg == "+" {
                out.push(std::mem::take(current));
                group = None;
            } else {
                current.push(arg.clone());
            }
        }
    }
    if let Some(current) = group {
        out.push(current);
    }
    out
}

fn check_find(verb: &str, args: &[String], scope: &Scope<'_>) -> Option<String> {
    if verb != "find" {
        return None;
    }
    let starts: Vec<String> = args
        .iter()
        .take_while(|arg| !arg.starts_with('-'))
        .cloned()
        .collect();
    let starts = if starts.is_empty() {
        vec![".".to_owned()]
    } else {
        starts
    };
    let mut writes = args.iter().any(|arg| arg == "-delete");
    let probe = if let Some((_name, root)) = scope.state.locked.first() {
        root.join("SKILL.md").to_string_lossy().into_owned()
    } else {
        scope.state.record.to_string_lossy().into_owned()
    };
    for command in find_exec_commands(args) {
        let replaced: Vec<String> = command
            .into_iter()
            .map(|word| if word == "{}" { probe.clone() } else { word })
            .collect();
        if !writes {
            writes = argv_refusal(scope, &replaced).is_some();
        }
    }
    if !writes {
        return None;
    }
    scope.first_hit(&starts, Some("any"))
}

fn code_refusal(scope: &Scope<'_>, code: &str) -> Option<String> {
    let writeish = [
        ".write(",
        "write_text",
        "write_bytes",
        "unlink(",
        "rmtree(",
        "rename(",
        "truncate(",
        "copyfile(",
        "copytree(",
        "os.replace(",
        "writeFile",
        "appendFile",
        "rmSync",
        "unlinkSync",
        "renameSync",
        "mkdirSync",
        "copyFile",
        "sed -i",
        "tee ",
        "rm ",
        "mv ",
        "cp ",
        "touch ",
    ];
    let looks_write = code.contains('>')
        || writeish.iter().any(|needle| code.contains(needle))
        || (code.contains("open(")
            && (code.contains("'w'")
                || code.contains("\"w\"")
                || code.contains("'a'")
                || code.contains("\"a\"")));
    if !looks_write {
        return None;
    }
    if let Some(reason) = hit(scope.state, scope.profile, Path::new(&scope.cwd), None) {
        return Some(reason);
    }
    if code.contains(".usage.json") {
        return Some(RECORD_REFUSAL.to_owned());
    }
    let skills_roots = skills_roots(scope.profile);
    let skills_root = skills_roots.first().cloned().unwrap_or_default();
    for (name, root) in &scope.state.locked {
        let root_str = root.to_string_lossy().into_owned();
        let relative = root
            .strip_prefix(&skills_root)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let base = root.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if code.contains(&root_str)
            || (!relative.is_empty() && code.contains(&format!("skills/{relative}")))
            || (!base.is_empty() && code.contains(&format!("skills/{base}")))
        {
            return Some(skill_refusal(name));
        }
    }
    None
}

fn argv_refusal(scope: &Scope<'_>, argv: &[String]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }
    let verb = Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned();
    let args = &argv[1..];
    if let Some(reason) = check_unlock(&verb, args) {
        return Some(reason);
    }
    if let Some(reason) = check_file_verbs(&verb, args, scope) {
        return Some(reason);
    }
    if let Some(reason) = check_inplace(&verb, args, scope) {
        return Some(reason);
    }
    if let Some(reason) = check_find(&verb, args, scope) {
        return Some(reason);
    }
    if let Some(reason) = check_git(&verb, args, scope) {
        return Some(reason);
    }
    if let Some(reason) = check_extract(&verb, args, scope) {
        return Some(reason);
    }
    check_interpreter(&verb, args, scope)
}

fn command_refusal_inner(
    profile: &Path,
    state: &GuardState,
    command: &str,
    cwd: &str,
    depth: usize,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    if command.contains("<<") {
        let scope = Scope {
            profile,
            state,
            cwd: cwd.to_owned(),
            env: env.clone(),
            depth,
        };
        if let Some(reason) = code_refusal(&scope, command) {
            return Some(reason);
        }
    }
    let mut env = env.clone();
    let mut cwd = cwd.to_owned();
    let mut subshells: Vec<String> = Vec::new();
    for segment in segments(&tokenize(command)) {
        let mut words: Vec<String> = if segment.argv.first().map(String::as_str) == Some("export") {
            segment.argv[1..].to_vec()
        } else {
            segment.argv.clone()
        };
        if !words.is_empty()
            && words.iter().all(|word| {
                word.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty() && name.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                })
            })
        {
            for word in &words {
                if let Some((name, value)) = word.split_once('=') {
                    env.insert(name.to_owned(), expand_vars(value, &env));
                }
            }
            words.clear();
        }
        for target in &segment.redirects {
            let expanded = expand_word(target, &cwd, &env);
            for path in expanded {
                if let Some(reason) = hit(state, profile, &path, None) {
                    return Some(reason);
                }
            }
        }
        let argv = strip_wrappers(words);
        if argv
            .first()
            .is_some_and(|word| matches!(word.as_str(), "cd" | "pushd"))
            && argv.len() > 1
        {
            if let Some(path) = expand_word(&argv[1], &cwd, &env).into_iter().next() {
                cwd = path.to_string_lossy().into_owned();
            }
        } else if !argv.is_empty() {
            let scope = Scope {
                profile,
                state,
                cwd: cwd.clone(),
                env: env.clone(),
                depth,
            };
            if let Some(reason) = argv_refusal(&scope, &argv) {
                return Some(reason);
            }
        }
        for ch in segment.separator.chars() {
            if ch == '(' {
                subshells.push(cwd.clone());
            } else if ch == ')' && !subshells.is_empty() {
                cwd = subshells.pop().unwrap_or(cwd);
            }
        }
    }
    None
}

/// Terminal guard: refusal text when `command` writes into a locked skill or the lock record,
/// or runs `hermes curator unlock`. An unreadable sidecar refuses writes into any skill.
pub fn command_refusal(profile: &Path, command: &str, cwd: &str) -> Option<String> {
    let state = guard_state(profile);
    if state.unreadable.is_none() && state.locked.is_empty() {
        return None;
    }
    let env = shell_env();
    let cwd = if cwd.is_empty() {
        std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_owned())
    } else {
        cwd.to_owned()
    };
    let reason = command_refusal_inner(profile, &state, command, &cwd, 0, &env);
    reason.map(|reason| match &state.unreadable {
        Some(detail) if reason != UNLOCK_REFUSAL => {
            if reason == RECORD_REFUSAL || reason.starts_with("Skill '") {
                UNREADABLE_RECORD_REFUSAL.replace("{detail}", detail)
            } else {
                reason
            }
        }
        _ => reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked_profile() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().to_path_buf();
        for rel in ["ops/locked-skill", "ops/free-skill", "training/accelerate"] {
            let path = profile.join("skills").join(rel).join("scripts");
            fs::create_dir_all(&path).unwrap();
            let display = if rel.ends_with("accelerate") {
                "huggingface-accelerate"
            } else {
                rel.rsplit('/').next().unwrap()
            };
            fs::write(
                profile.join("skills").join(rel).join("SKILL.md"),
                format!("---\nname: {display}\ndescription: x\n---\nbody\n"),
            )
            .unwrap();
        }
        assert!(skill_usage::set_locked(&profile, "locked-skill", true));
        (dir, profile)
    }

    #[test]
    fn path_guard_refuses_locked_skill_and_record_only() {
        let (_dir, profile) = locked_profile();
        let locked = profile.join("skills/ops/locked-skill/SKILL.md");
        let free = profile.join("skills/ops/free-skill/SKILL.md");
        assert!(
            path_refusal(&profile, &[locked])
                .unwrap()
                .contains("locked")
        );
        assert!(path_refusal(&profile, &[profile.join("skills/.usage.json")]).is_some());
        assert!(path_refusal(&profile, &[free]).is_none());
        assert!(path_refusal(&profile, &[profile.join("notes.md")]).is_none());
    }

    #[test]
    fn command_guard_blocks_writes_and_unlock_but_allows_reads() {
        let (dir, profile) = locked_profile();
        let home = dir.path();
        let lock_dir = profile.join("skills/ops/locked-skill");
        let cases: &[(&str, bool)] = &[
            ("echo x > {L}/SKILL.md", true),
            ("sed -i s/a/b/ {L}/SKILL.md", true),
            ("cd {L} && echo x > SKILL.md", true),
            ("rm -rf {H}/skills/ops", true),
            ("git -C {L} checkout -- .", true),
            ("bash -c 'cp /etc/hosts {L}/SKILL.md'", true),
            ("python3 -c \"open('{L}/SKILL.md','w').write('x')\"", true),
            ("echo {} > {H}/skills/.usage.json", true),
            ("hermes curator unlock locked-skill", true),
            ("echo checking\nsed -i s/body/x/ {L}/SKILL.md", true),
            ("sudo -u root rm -rf {L}", true),
            ("cd {L} && (cd /) ; echo x > SKILL.md", true),
            ("cp -t {L} {H}/SKILL.md", true),
            ("cp --target-directory={L} {H}/SKILL.md", true),
            ("cp -r {H}/locked-skill {H}/skills/ops", true),
            ("tar xf {H}/a.tar -C {H}/skills/ops", true),
            ("sed -i s/body/x/ {H}/skills/ops/*/SKILL.md", true),
            ("p={L}/SKILL.md; printf x > \"$p\"", true),
            ("export D={L} && cp /etc/hosts $D/SKILL.md", true),
            (
                "cd {L} && python3 -c \"from pathlib import Path; Path('SKILL.md').write_text('x')\"",
                true,
            ),
            (
                "find {H}/skills -name SKILL.md -exec sed -i s/a/b/ {} +",
                true,
            ),
            ("cat {L}/SKILL.md", false),
            ("python3 {L}/scripts/run.py > {H}/out.log 2>&1", false),
            ("cp {L}/SKILL.md {H}/copy.md", false),
            ("echo x > {H}/skills/ops/free-skill/SKILL.md", false),
            ("git -C {L} log --oneline", false),
            ("tar xf {H}/a.tar -C {H}", false),
            ("python3 -c \"print(open('{L}/SKILL.md').read())\"", false),
            ("find {H}/skills -name SKILL.md -exec cat {} +", false),
            ("p={H}/out.txt; echo x > \"$p\"", false),
            ("cp -r {H}/new-skill {H}/skills/ops/new-skill", false),
        ];
        for (template, blocked) in cases {
            let command = template
                .replace("{L}", &lock_dir.to_string_lossy())
                .replace("{H}", &home.to_string_lossy());
            let reason = command_refusal(&profile, &command, &home.to_string_lossy());
            assert_eq!(reason.is_some(), *blocked, "{command}: {reason:?}");
        }
    }

    #[test]
    fn lock_resolves_by_display_name_and_categorized_path() {
        let (_dir, profile) = locked_profile();
        assert!(skill_usage::set_locked(&profile, "accelerate", true));
        assert!(is_locked_skill(&profile, "huggingface-accelerate", None));
        assert!(is_locked_skill(&profile, "training/accelerate", None));
        assert!(!is_locked_skill(&profile, "free-skill", None));
    }

    #[test]
    fn damaged_sidecar_fails_closed_and_repair_restores_guards() {
        let (_dir, profile) = locked_profile();
        fs::write(skill_usage::usage_path(&profile), "{\"locked-skill\": ").unwrap();
        let free = profile.join("skills/ops/free-skill/SKILL.md");
        let refusal = path_refusal(&profile, std::slice::from_ref(&free)).unwrap();
        assert!(refusal.contains("cannot be read"), "{refusal}");
        let command = format!("echo x > {}/SKILL.md", free.parent().unwrap().display());
        let refusal = command_refusal(&profile, &command, &profile.to_string_lossy()).unwrap();
        assert!(refusal.contains("cannot be read"), "{refusal}");
        // Reading and unrelated paths stay allowed.
        assert!(
            command_refusal(
                &profile,
                &format!("cat {}", free.display()),
                &profile.to_string_lossy()
            )
            .is_none()
        );
        assert!(path_refusal(&profile, &[profile.join("notes.md")]).is_none());
        fs::write(
            skill_usage::usage_path(&profile),
            "{\"locked-skill\": {\"locked\": true}}",
        )
        .unwrap();
        assert!(path_refusal(&profile, &[free]).is_none());
        let locked = profile.join("skills/ops/locked-skill/SKILL.md");
        assert!(
            path_refusal(&profile, &[locked])
                .unwrap()
                .contains("locked")
        );
    }
}
