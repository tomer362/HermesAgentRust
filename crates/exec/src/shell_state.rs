//! Bash session snapshots and per-command wrappers (upstream
//! `terminal_backends/environment_session_env.py`).
//!
//! A login-shell bootstrap captures exported env, functions and aliases into a private snapshot
//! file; each command sources that snapshot, runs in the session cwd, re-dumps env (unless
//! `persistent_shell` is off) and emits control lines for the final cwd and `PIPESTATUS`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::shell_secrets::{
    GEN_PREFIX, SecretHandoff, parse_records, secret_dump_function, secret_markers,
    split_secret_marker,
};

/// POSIX single-quote escaping (`shlex.quote`).
pub fn shell_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    if text
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || "_-./:@%+=,".contains(ch))
    {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Quote a `cd` target while preserving `~` expansion.
pub fn quote_cwd_for_cd(cwd: &str) -> String {
    if cwd == "~" {
        return cwd.to_owned();
    }
    if cwd == "~/" {
        return "$HOME".to_owned();
    }
    if let Some(rest) = cwd.strip_prefix("~/") {
        return format!("$HOME/{}", shell_quote(rest));
    }
    shell_quote(cwd)
}

const SNAP_TMP_SUFFIX: &str = ".tmp.XXXXXXXXXX";

/// One persistent shell session's snapshot and control markers.
pub struct ShellState {
    session_id: String,
    snapshot_path: String,
    persist_env: bool,
    init_files: Vec<String>,
    ready: AtomicBool,
    /// In-memory secret declarations, keyed by snapshot generation.
    secrets: Arc<SecretHandoff>,
    /// Generation of the command whose output has not been parsed yet.
    pending_generation: Mutex<Option<String>>,
    /// Keep the snapshot file on drop (disk-durable across restarts).
    durable: bool,
    /// Plugin session-env names excluded from shell snapshots (`context.register_session_env`):
    /// injected per command from process env, never persisted across sessions.
    excluded_names: Vec<String>,
}

/// Resolve the shell init files sourced before the local login-shell bootstrap
/// (`_resolve_shell_init_files`): `~`/`$VAR` expansions are applied and missing files
/// dropped. An explicit list always overrides `auto_source_bashrc`.
pub fn resolve_shell_init_files(
    explicit: &[String],
    auto_source_bashrc: bool,
    home: &Path,
    env_lookup: impl Fn(&str) -> Option<String>,
    windows: bool,
) -> Vec<String> {
    let candidates: Vec<String> = if !explicit.is_empty() {
        explicit.to_vec()
    } else if auto_source_bashrc && !windows {
        vec![
            "~/.profile".to_owned(),
            "~/.bash_profile".to_owned(),
            "~/.bashrc".to_owned(),
        ]
    } else {
        Vec::new()
    };
    let mut resolved = Vec::new();
    for raw in candidates {
        let expanded = expand_shell_init_path(raw.trim(), home, &env_lookup);
        if !expanded.as_os_str().is_empty() && expanded.is_file() {
            let text = expanded.to_string_lossy().into_owned();
            if !resolved.contains(&text) {
                resolved.push(text);
            }
        }
    }
    resolved
}

fn expand_shell_init_path(
    raw: &str,
    home: &Path,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> PathBuf {
    if raw.is_empty() {
        return PathBuf::new();
    }
    let expanded_home = if raw == "~" {
        home.display().to_string()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest).display().to_string()
    } else {
        raw.to_owned()
    };
    let mut out = String::new();
    let chars: Vec<char> = expanded_home.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if index + 1 < chars.len()
            && chars[index + 1] == '{'
            && let Some(close) = chars[index + 2..].iter().position(|ch| *ch == '}')
        {
            let name: String = chars[index + 2..index + 2 + close].iter().collect();
            match env_lookup(&name) {
                Some(value) => out.push_str(&value),
                None => out.extend(&chars[index..index + 3 + close]),
            }
            index = index + 3 + close;
            continue;
        }
        let start = index + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        if end > start {
            let name: String = chars[start..end].iter().collect();
            match env_lookup(&name) {
                Some(value) => out.push_str(&value),
                None => out.extend(&chars[index..end]),
            }
            index = end;
            continue;
        }
        out.push('$');
        index += 1;
    }
    PathBuf::from(out)
}

/// Guarded `source` prelude (`_prepend_shell_init`) for the configured init files.
pub fn prepend_shell_init(command: &str, files: &[String]) -> String {
    if files.is_empty() {
        return command.to_owned();
    }
    let mut lines = vec!["set +e".to_owned()];
    for path in files {
        lines.push(format!(
            "[ -r {} ] && . {} 2>/dev/null || true",
            shell_quote(path),
            shell_quote(path)
        ));
    }
    format!("{}\n{command}", lines.join("\n"))
}

/// Re-append PATH entries a login profile dropped (`_append_dropped_path_entries`). A login
/// profile can reset PATH outright (Debian `/etc/profile`), and the snapshot's `export -p` then
/// pins that reset PATH over every later spawn; dropped absolute dirs are appended AFTER the
/// login PATH in parent order, never duplicating present entries and skipping missing dirs.
/// Background `bash -lic` spawns use the same prelude so both paths agree.
pub fn append_dropped_path_entries(command: &str, parent_path: &str, windows: bool) -> String {
    if windows {
        return command.to_owned();
    }
    let mut entries: Vec<String> = Vec::new();
    for entry in parent_path.split(':') {
        if entry.is_empty() {
            continue;
        }
        let path = Path::new(entry);
        if path.is_absolute() && !path.is_dir() {
            continue;
        }
        if !entries.iter().any(|existing| existing == entry) {
            entries.push(entry.to_owned());
        }
    }
    if entries.is_empty() {
        return command.to_owned();
    }
    let quoted: Vec<String> = entries.iter().map(|entry| shell_quote(entry)).collect();
    let restore = format!(
        "for __hermes_p in {}; do case \":$PATH:\" in *\":$__hermes_p:\"*) ;; *) PATH=\"${{PATH:+$PATH:}}$__hermes_p\" ;; esac; done; unset __hermes_p; export PATH",
        quoted.join(" ")
    );
    format!("{restore}\n{command}")
}

/// Local session scratch directory (`LocalEnvironment.get_temp_dir`): a configured existing
/// absolute `terminal.temp_dir` wins, else the profile's real `cache/terminal` storage, then
/// the OS temp directory. Remote backends stay on `/tmp` inside the sandbox.
pub fn resolve_terminal_temp_dir(configured: &str, backend: &str, profile: &Path) -> PathBuf {
    let configured = configured.trim();
    if !configured.is_empty() {
        let path = Path::new(configured);
        if path.is_absolute() && path.is_dir() {
            return path.to_path_buf();
        }
    }
    if backend.trim().eq_ignore_ascii_case("local") {
        let cache = profile.join("cache").join("terminal");
        if std::fs::create_dir_all(&cache).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700));
            }
            return cache;
        }
        return std::env::temp_dir();
    }
    PathBuf::from("/tmp")
}

/// Marker lines stripped from command output.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedOutput {
    pub output: String,
    pub cwd: Option<String>,
    pub pipeline_status: Option<Vec<i64>>,
}

impl ShellState {
    pub fn new(
        session_id: impl Into<String>,
        snapshot_path: impl Into<String>,
        persist_env: bool,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            snapshot_path: snapshot_path.into(),
            persist_env,
            init_files: Vec::new(),
            ready: AtomicBool::new(false),
            secrets: Arc::new(SecretHandoff::new()),
            pending_generation: Mutex::new(None),
            durable: false,
            excluded_names: Vec::new(),
        }
    }

    /// Keep this snapshot on disk across host restarts and resume from an existing file.
    pub fn with_durable(mut self, durable: bool) -> Self {
        self.durable = durable;
        if durable && Path::new(&self.snapshot_path).is_file() {
            self.ready.store(true, Ordering::Relaxed);
        }
        self
    }

    pub fn is_durable(&self) -> bool {
        self.durable
    }

    /// Names that must travel through the in-memory secret handoff (profile `.env` keys).
    pub fn with_secret_names<I, S>(self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        self.secrets.add_names(names);
        self
    }

    pub fn secret_handoff(&self) -> Arc<SecretHandoff> {
        Arc::clone(&self.secrets)
    }

    /// Names that must be excluded from the shell snapshot dump (plugin session env).
    pub fn with_excluded_names<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut cleaned: Vec<String> = names
            .into_iter()
            .map(|name| name.as_ref().trim().to_owned())
            .filter(|name| crate::shell_secrets::valid_env_name(name))
            .collect();
        cleaned.sort();
        cleaned.dedup();
        self.excluded_names = cleaned;
        self
    }

    fn excluded_unset_suffix(&self) -> String {
        self.excluded_names
            .iter()
            .map(|name| format!(" {}", shell_quote(name)))
            .collect::<String>()
    }

    fn set_pending_generation(&self, generation: String) {
        *self
            .pending_generation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(generation);
    }

    fn secret_dump(&self) -> String {
        let (start, end) = secret_markers(&self.session_id);
        format!(
            "{}\n__hermes_secret_dump",
            secret_dump_function(&self.secrets.names(), &start, &end)
        )
    }

    /// Login-shell init files sourced before the snapshot bootstrap (local sessions).
    pub fn with_init_files(mut self, init_files: Vec<String>) -> Self {
        self.init_files = init_files;
        self
    }

    pub fn init_files(&self) -> &[String] {
        &self.init_files
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn snapshot_path(&self) -> &str {
        &self.snapshot_path
    }

    pub fn persist_env(&self) -> bool {
        self.persist_env
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    pub fn mark_not_ready(&self) {
        self.ready.store(false, Ordering::Relaxed);
    }

    pub fn cwd_marker(&self) -> String {
        format!("__HERMES_CWD_{}__", self.session_id)
    }

    pub fn pipe_marker(&self) -> String {
        format!("__HERMES_PIPE_{}__", self.session_id)
    }

    pub fn cwd_fallback_marker(&self) -> String {
        format!("__HERMES_CWDFB_{}__", self.session_id)
    }

    fn quoted_snapshot(&self) -> String {
        shell_quote(&self.snapshot_path)
    }

    /// Login-shell bootstrap that captures env/functions/aliases into the snapshot atomically.
    pub fn bootstrap_script(&self, cwd: &str) -> String {
        let snap = self.quoted_snapshot();
        let tmp = shell_quote(&format!("{}{}", self.snapshot_path, SNAP_TMP_SUFFIX));
        let cwd_q = quote_cwd_for_cd(cwd);
        let marker = self.cwd_marker();
        let generation = self.secrets.new_generation();
        let generation_q = shell_quote(&generation);
        self.set_pending_generation(generation);
        let secret_fn = self.secret_dump();
        let excluded_unset = self.excluded_unset_suffix();
        let script = format!(
            "umask 077\n\
             __hermes_snap_tmp=$(mktemp {tmp}) || exit 1\n\
             builtin printf '{GEN_PREFIX}%s\\n' {generation_q} >| \"$__hermes_snap_tmp\"\n\
             {secret_fn}\n\
             {{ ( unset ${{!HERMES_SESSION_*}} ${{!HERMES_CRON_AUTO_DELIVER_*}} AI_AGENT HERMES_AGENT \
             HERMES_DELEGATED_CHILD_CONTEXT HERMES_CRON_SESSION ${{!HERMES_RPC_*}} HERMES_KERNEL_DIR \
             HERMES_UI_SESSION_ID{excluded_unset} 2>/dev/null; builtin export -n SHELLOPTS BASHOPTS 2>/dev/null; \
             export -p; ) || true; }} >> \"$__hermes_snap_tmp\"\n\
             __hermes_fns=$(declare -F | awk '{{print $3}}' | grep -vE '^_[^_]') || true\n\
             [ -n \"$__hermes_fns\" ] && declare -f $__hermes_fns >> \"$__hermes_snap_tmp\" 2>/dev/null || true\n\
             alias -p >> \"$__hermes_snap_tmp\"\n\
             echo 'shopt -s expand_aliases' >> \"$__hermes_snap_tmp\"\n\
             echo 'set +e' >> \"$__hermes_snap_tmp\"\n\
             echo 'set +u' >> \"$__hermes_snap_tmp\"\n\
             mv -f \"$__hermes_snap_tmp\" {snap} || rm -f \"$__hermes_snap_tmp\"\n\
             builtin cd -- {cwd_q} 2>/dev/null || true\n\
             printf '\\n{marker}%s{marker}\\n' \"$(pwd -P)\"\n"
        );
        prepend_shell_init(&script, &self.init_files)
    }

    /// Per-command bash script: source snapshot, restore secrets from stdin, cd, run, re-dump env,
    /// emit control lines. Returns `(script, secret_stdin)` to pass as the command's stdin.
    pub fn prepare_wrapped_command(
        &self,
        command: &str,
        cwd: &str,
        cwd_fallback: bool,
    ) -> (String, Option<String>) {
        let restore = if self.is_ready() {
            self.secrets.restore_payload(&self.snapshot_path)
        } else {
            None
        };
        let generation = self.secrets.new_generation();
        self.set_pending_generation(generation.clone());
        let snap = self.quoted_snapshot();
        let tmp = shell_quote(&format!("{}{}", self.snapshot_path, SNAP_TMP_SUFFIX));
        let cwd_q = quote_cwd_for_cd(cwd);
        let marker = self.cwd_marker();
        let pipe_marker = self.pipe_marker();
        let fallback_marker = self.cwd_fallback_marker();
        let escaped = command.replace('\'', "'\\''");
        let can_capture = !command.contains("<<") && !command.ends_with('\\');
        let run = if can_capture {
            format!(
                "eval '{escaped}\n\n__hermes_rc=$? __hermes_ps=(\"${{PIPESTATUS[@]}}\"); (exit $__hermes_rc) && :'"
            )
        } else {
            format!("eval '{escaped}'")
        };
        let mut parts: Vec<String> = Vec::new();
        if self.is_ready() {
            parts.push(format!("source {snap} >/dev/null 2>&1 || true"));
        }
        if restore.is_some() {
            parts.push(
                "IFS= builtin read -r -d '' __hermes_d <&0 || :; builtin eval \"${__hermes_d-}\"; builtin unset __hermes_d".to_owned(),
            );
        }
        parts.push(
            "export AI_AGENT=\"${AI_AGENT:-hermes-agent}\" HERMES_AGENT=\"${HERMES_AGENT:-true}\""
                .to_owned(),
        );
        parts.push("export GIT_PAGER=\"${GIT_PAGER:-cat}\" PAGER=\"${PAGER:-cat}\"".to_owned());
        if cwd_fallback {
            parts.push(format!(
                "builtin cd -- {cwd_q} 2>/dev/null || {{ __hermes_d={cwd_q}\n\
                 while [ -n \"$__hermes_d\" ] && ! builtin cd -- \"$__hermes_d\" 2>/dev/null; do\n\
                 case $__hermes_d in /*/*|[!/]*/*) __hermes_d=${{__hermes_d%/*}};; /?*) __hermes_d=/;; *) __hermes_d=;; esac\n\
                 done\n\
                 [ -n \"$__hermes_d\" ] || builtin cd -- \"$HOME\" 2>/dev/null || builtin cd / || exit 126\n\
                 printf '\\n{fallback_marker}%s{fallback_marker}\\n' \"$(pwd -P)\"; }}"
            ));
        } else {
            parts.push(format!("builtin cd -- {cwd_q} || exit 126"));
        }
        parts.push(run);
        parts.push("__hermes_ec=$?".to_owned());
        parts.push("umask 077".to_owned());
        if self.is_ready() && self.persist_env {
            let dump = self.export_dump_script("\"$__hermes_snap_tmp\"", &generation);
            parts.push(format!(
                "__hermes_snap_tmp=$(mktemp {tmp}) && {{ {dump} && mv -f \"$__hermes_snap_tmp\" {snap}; }} 2>/dev/null || rm -f \"$__hermes_snap_tmp\" 2>/dev/null || true"
            ));
        }
        if can_capture {
            parts.push(format!(
                "printf '\\n{pipe_marker}%s{pipe_marker}\\n' \"${{__hermes_ps[*]-}}\""
            ));
        }
        parts.push(format!("printf '\\n{marker}%s{marker}\\n' \"$(pwd -P)\""));
        parts.push("exit $__hermes_ec".to_owned());
        (parts.join("\n"), restore)
    }

    /// Per-command bash script: source snapshot, cd, run, re-dump env, emit control lines.
    pub fn wrap_command(&self, command: &str, cwd: &str, cwd_fallback: bool) -> String {
        self.prepare_wrapped_command(command, cwd, cwd_fallback).0
    }

    fn export_dump_script(&self, target: &str, generation: &str) -> String {
        let generation_q = shell_quote(generation);
        let secret_fn = self.secret_dump();
        let excluded_unset = self.excluded_unset_suffix();
        format!(
            "builtin printf '{GEN_PREFIX}%s\\n' {generation_q} >| {target}\n\
             {secret_fn}\n\
             {{ ( unset ${{!HERMES_SESSION_*}} ${{!HERMES_CRON_AUTO_DELIVER_*}} AI_AGENT HERMES_AGENT \
             HERMES_DELEGATED_CHILD_CONTEXT HERMES_CRON_SESSION ${{!HERMES_RPC_*}} HERMES_KERNEL_DIR \
             HERMES_UI_SESSION_ID{excluded_unset} 2>/dev/null; builtin export -n SHELLOPTS BASHOPTS 2>/dev/null; \
             export -p; ) || true; }} >> {target}"
        )
    }

    /// Parse and strip the wrapper's cwd / pipeline-status control lines from command output.
    pub fn parse_output(&self, output: &str) -> ParsedOutput {
        let generation = self
            .pending_generation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let (start_marker, end_marker) = secret_markers(&self.session_id);
        let mut text = output.to_owned();
        if let Some((payload, cleaned)) = split_secret_marker(&text, &start_marker, &end_marker) {
            text = cleaned;
            if let (Some(payload), Some(generation)) = (payload, generation)
                && let Some(declarations) = parse_records(payload.as_bytes())
            {
                self.secrets
                    .record(&self.snapshot_path, &generation, declarations);
            }
        }
        let mut parsed = ParsedOutput {
            output: text,
            ..ParsedOutput::default()
        };
        let pipe_marker = self.pipe_marker();
        if let Some((statuses, cleaned)) = split_marker(&parsed.output, &pipe_marker) {
            parsed.output = cleaned;
            if let Some(statuses) = statuses {
                let values: Option<Vec<i64>> = statuses
                    .split_whitespace()
                    .map(|part| part.parse::<i64>().ok())
                    .collect();
                if let Some(values) = values {
                    parsed.pipeline_status = Some(values);
                }
            }
        }
        if let Some((cwd, cleaned)) = split_marker(&parsed.output, &self.cwd_marker()) {
            if let Some(cwd) = cwd.filter(|value| !value.is_empty()) {
                parsed.cwd = Some(cwd);
            }
            parsed.output = cleaned;
        }
        parsed
    }

    /// Strip a leading `cwd_fallback` control line when the wrapper walked up from a dead cwd.
    pub fn parse_cwd_fallback(&self, output: &str) -> Option<(String, String)> {
        split_marker(output, &self.cwd_fallback_marker())
            .and_then(|(value, cleaned)| value.filter(|v| !v.is_empty()).map(|v| (v, cleaned)))
    }
}

/// Locate the last `marker<value>marker` pair in output (`_split_cwd_marker`).
pub fn split_marker(output: &str, marker: &str) -> Option<(Option<String>, String)> {
    let last = output.rfind(marker)?;
    let search_start = last.saturating_sub(4096);
    let first = output[..last]
        .rfind(marker)
        .filter(|first| *first >= search_start)?;
    let value = &output[first + marker.len()..last];
    let value = (!value.is_empty()).then(|| value.to_owned());
    let line_start = output[..first].rfind('\n').unwrap_or(first);
    let line_end = output[last + marker.len()..]
        .find('\n')
        .map_or(output.len(), |index| last + marker.len() + index + 1);
    Some((
        value,
        format!("{}{}", &output[..line_start], &output[line_end..]),
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn quotes_like_posix_shell() {
        assert_eq!(shell_quote("plain/path-1"), "plain/path-1");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(quote_cwd_for_cd("~/my dir"), "$HOME/'my dir'");
        assert_eq!(quote_cwd_for_cd("~"), "~");
    }

    #[test]
    fn marker_parsing_strips_control_lines_and_keeps_verbatim_paths() {
        let state = ShellState::new("abc", "/tmp/snap.sh", true);
        let cwd_marker = state.cwd_marker();
        let pipe_marker = state.pipe_marker();
        let raw = format!(
            "out line\n\n{pipe_marker}0 1 2{pipe_marker}\n\n{cwd_marker}/dir with trailing /{cwd_marker}\n"
        );
        let parsed = state.parse_output(&raw);
        assert_eq!(parsed.output, "out line\n");
        assert_eq!(parsed.cwd.as_deref(), Some("/dir with trailing /"));
        assert_eq!(parsed.pipeline_status, Some(vec![0, 1, 2]));
    }

    #[test]
    fn wrapper_preserves_exit_code_and_cwd_and_bootstrap_writes_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        let state = ShellState::new("test", snap.to_string_lossy(), true);
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let bootstrap = state.bootstrap_script(&work.to_string_lossy());
        let out = std::process::Command::new("bash")
            .args(["-c", &bootstrap])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(
            parsed.cwd.as_deref(),
            Some(work.canonicalize().unwrap().to_str().unwrap())
        );
        assert!(snap.exists());
        state.mark_ready();
        let sub = work.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let wrapped = state.wrap_command(
            &format!("cd {} && export SNAP_VAR=kept && echo hi", sub.display()),
            &work.to_string_lossy(),
            false,
        );
        let out = std::process::Command::new("bash")
            .args(["-c", &wrapped])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(parsed.output.contains("hi"), "{:?}", parsed.output);
        assert_eq!(
            parsed.cwd.as_deref(),
            Some(sub.canonicalize().unwrap().to_str().unwrap())
        );
        // Next command sees the exported variable from the snapshot.
        let wrapped =
            state.wrap_command("printf '%s' \"$SNAP_VAR\"", &sub.to_string_lossy(), false);
        let out = std::process::Command::new("bash")
            .args(["-c", &wrapped])
            .output()
            .unwrap();
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.output, "kept");
    }

    #[test]
    fn persist_env_false_keeps_snapshot_exports_out() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        let state = ShellState::new("never", snap.to_string_lossy(), false);
        let work = dir.path().to_string_lossy().into_owned();
        let bootstrap = state.bootstrap_script(&work);
        let out = std::process::Command::new("bash")
            .args(["-c", &bootstrap])
            .output()
            .unwrap();
        assert!(out.status.success());
        state.mark_ready();
        let wrapped = state.wrap_command("export EPHEMERAL=1; pwd", &work, false);
        let out = std::process::Command::new("bash")
            .args(["-c", &wrapped])
            .output()
            .unwrap();
        assert!(out.status.success());
        let wrapped = state.wrap_command("printf '%s' \"${EPHEMERAL-unset}\"", &work, false);
        let out = std::process::Command::new("bash")
            .args(["-c", &wrapped])
            .output()
            .unwrap();
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.output, "unset");
    }

    #[test]
    fn session_vars_never_enter_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        let state = ShellState::new("iso", snap.to_string_lossy(), true);
        let bootstrap = state.bootstrap_script(dir.path().to_string_lossy().as_ref());
        let out = std::process::Command::new("bash")
            .env("HERMES_SESSION_ID", "foreign-session")
            .env("HERMES_RPC_TOKEN", "secret-rpc")
            .env("KEEP_ME", "yes")
            .args(["-c", &bootstrap])
            .output()
            .unwrap();
        assert!(out.status.success());
        let snapshot = std::fs::read_to_string(&snap).unwrap();
        assert!(!snapshot.contains("foreign-session"));
        assert!(!snapshot.contains("secret-rpc"));
        assert!(snapshot.contains("KEEP_ME"));
    }

    fn run_bash(script: &str, env: &[(&str, &str)], stdin: Option<&str>) -> std::process::Output {
        use std::io::Write;
        let mut command = std::process::Command::new("bash");
        command
            .arg("-c")
            .arg(script)
            .envs(env.iter().copied())
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(data) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(data.as_bytes()).unwrap();
        }
        child.wait_with_output().unwrap()
    }

    #[test]
    fn secret_exports_never_reach_snapshot_and_restore_through_stdin_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        let state = ShellState::new("sec", snap.to_string_lossy(), true)
            .with_secret_names(["ODD_CUSTOM_NAME"]);
        let work = dir.path().to_string_lossy().into_owned();
        let bootstrap = state.bootstrap_script(&work);
        let out = run_bash(
            &bootstrap,
            &[
                ("PORTAL_CLIENT_SECRET", "SYNTH-dotenv"),
                ("ODD_CUSTOM_NAME", "SYNTH-dotenv-custom"),
                ("KEEP_ME", "ordinary"),
            ],
            None,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(parsed.output.trim().is_empty(), "{:?}", parsed.output);
        let snapshot = std::fs::read_to_string(&snap).unwrap();
        assert!(!snapshot.contains("SYNTH"), "{snapshot}");
        assert!(snapshot.contains("KEEP_ME"), "{snapshot}");
        assert!(snapshot.starts_with(GEN_PREFIX), "{snapshot}");

        state.mark_ready();
        let export = "export CAROL_CLIENT_SECRET='SYNTH-a b' github_token=SYNTH-lower \
            GitHub_Token=SYNTH-mixed SESSION_COOKIE=SYNTH-cookie \
            slack_webhook_url=https://hooks/SYNTH-hook DATABASE_URL=postgres://u:SYNTH-pw@db/app \
            MULTI_TOKEN=$'SYNTH-l1\\nSYNTH-l2'; readonly RO_TOKEN=SYNTH-ro; export RO_TOKEN; \
            declare -ax API_TOKEN=(SYNTH-one 'SYNTH two'); unset ODD_CUSTOM_NAME";
        let (script, stdin) = state.prepare_wrapped_command(export, &work, false);
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(parsed.output.is_empty(), "{:?}", parsed.output);
        let snapshot = std::fs::read_to_string(&snap).unwrap();
        assert!(!snapshot.contains("SYNTH"), "{snapshot}");
        assert!(snapshot.contains("KEEP_ME"), "{snapshot}");
        // Re-introducing a name the session once held stays secret.
        let (script, stdin) = state.prepare_wrapped_command(
            "export ODD_CUSTOM_NAME=SYNTH-reintroduced",
            &work,
            false,
        );
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(out.status.success());
        let _ = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(!std::fs::read_to_string(&snap).unwrap().contains("SYNTH"));

        let (script, stdin) = state.prepare_wrapped_command(
            "printf '%s|%s|%s|%s|%s|%s|%s' \"$RO_TOKEN\" \"$ODD_CUSTOM_NAME\" \"${#API_TOKEN[@]}\" \"${API_TOKEN[1]}\" \"$CAROL_CLIENT_SECRET\" \"$PORTAL_CLIENT_SECRET\" \"$KEEP_ME\"",
            &work,
            false,
        );
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(
            parsed.output.trim(),
            "SYNTH-ro|SYNTH-reintroduced|2|SYNTH two|SYNTH-a b|SYNTH-dotenv|ordinary"
        );
        assert!(!std::fs::read_to_string(&snap).unwrap().contains("SYNTH"));

        // A secret larger than the cwd marker window still travels through stdin, not env/disk.
        let (script, stdin) = state.prepare_wrapped_command(
            "export BIG_TOKEN=\"$(head -c 80000 /dev/zero | tr '\\0' '\"')\"",
            &work,
            false,
        );
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let _ = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(
            !std::fs::read_to_string(&snap)
                .unwrap()
                .contains("BIG_TOKEN")
        );
        let (script, stdin) =
            state.prepare_wrapped_command("printf '%s' \"${#BIG_TOKEN}\"", &work, false);
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.output.trim(), "80000");
    }

    #[test]
    fn durable_snapshot_survives_drop_and_reopens_for_the_same_path() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("durable.sh");
        let work = dir.path().to_string_lossy().into_owned();
        let state = ShellState::new("dur1", snap.to_string_lossy(), true).with_durable(true);
        let bootstrap = state.bootstrap_script(&work);
        let out = run_bash(&bootstrap, &[("KEEP_ME", "ordinary")], None);
        assert!(out.status.success());
        state.mark_ready();
        let (script, stdin) =
            state.prepare_wrapped_command("export DURABLE_VAR=kept-across-restart", &work, false);
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(out.status.success());
        let _ = state.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert!(snap.is_file());
        // Simulate a fresh host process: a new ShellState on the same path is ready and sources it.
        let restarted = ShellState::new("dur2", snap.to_string_lossy(), true).with_durable(true);
        assert!(restarted.is_ready());
        let (script, stdin) =
            restarted.prepare_wrapped_command("printf '%s' \"$DURABLE_VAR\"", &work, false);
        let out = run_bash(&script, &[], stdin.as_deref());
        assert!(out.status.success());
        let parsed = restarted.parse_output(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(parsed.output, "kept-across-restart");
    }

    #[test]
    fn shell_init_resolution_expands_and_orders_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let profile = home.join(".profile");
        let bash_profile = home.join(".bash_profile");
        let bashrc = home.join(".bashrc");
        std::fs::write(&profile, "export FROM_PROFILE=1\n").unwrap();
        std::fs::write(&bash_profile, "export FROM_BASH_PROFILE=1\n").unwrap();
        std::fs::write(&bashrc, "export FROM_BASHRC=1\n").unwrap();
        let resolved = resolve_shell_init_files(&[], true, &home, |_| None, false);
        assert_eq!(
            resolved,
            vec![
                profile.to_string_lossy().into_owned(),
                bash_profile.to_string_lossy().into_owned(),
                bashrc.to_string_lossy().into_owned(),
            ]
        );
        assert!(resolve_shell_init_files(&[], false, &home, |_| None, false).is_empty());
        assert!(resolve_shell_init_files(&[], true, &home, |_| None, true).is_empty());

        // Explicit entries override auto-sourcing; missing files are dropped and `$VAR` expands.
        let missing = home.join("missing.sh");
        let explicit = vec![
            missing.to_string_lossy().into_owned(),
            "$INIT_DIR/custom.sh".to_owned(),
            "~/with'quote.sh".to_owned(),
        ];
        let custom_dir = home.join("init");
        std::fs::create_dir_all(&custom_dir).unwrap();
        std::fs::write(custom_dir.join("custom.sh"), "export CUSTOM=1\n").unwrap();
        std::fs::write(home.join("with'quote.sh"), "export QUOTED=1\n").unwrap();
        let resolved = resolve_shell_init_files(
            &explicit,
            true,
            &home,
            |name| (name == "INIT_DIR").then(|| custom_dir.to_string_lossy().into_owned()),
            false,
        );
        assert_eq!(
            resolved,
            vec![
                custom_dir.join("custom.sh").to_string_lossy().into_owned(),
                home.join("with'quote.sh").to_string_lossy().into_owned(),
            ]
        );
    }

    #[test]
    fn bootstrap_sources_init_files_before_capturing_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let snap = dir.path().join("snap.sh");
        let init = dir.path().join("init' file.sh");
        std::fs::write(
            &init,
            "export FROM_SHELL_INIT=init-ok\nexport PATH=\"/opt/hermes-init/bin:$PATH\"\n",
        )
        .unwrap();
        let state = ShellState::new("init", snap.to_string_lossy(), true)
            .with_init_files(vec![init.to_string_lossy().into_owned()]);
        let script = state.bootstrap_script(dir.path().to_string_lossy().as_ref());
        let out = std::process::Command::new("bash")
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let snapshot = std::fs::read_to_string(&snap).unwrap();
        assert!(snapshot.contains("FROM_SHELL_INIT"), "{snapshot}");
        assert!(snapshot.contains("init-ok"), "{snapshot}");
        // Single quotes in the path are sh-quoted instead of breaking the prelude.
        assert!(script.contains("init'\\'' file.sh"), "{script}");
    }

    #[test]
    fn dropped_path_entries_are_reappended_after_login_and_skip_missing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("bin one");
        let second = dir.path().join("bin-two");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let missing = dir.path().join("missing");
        let parent = format!(
            "/opt/system:{}:{}:{}:relative",
            missing.display(),
            first.display(),
            second.display()
        );
        let script = append_dropped_path_entries("echo hi", &parent, false);
        assert!(script.ends_with("\necho hi"), "{script}");
        let restore = script.lines().next().unwrap();
        assert!(restore.starts_with("for __hermes_p in "), "{restore}");
        assert!(!restore.contains("/opt/system"), "{restore}");
        assert!(
            restore.contains(&shell_quote(&first.to_string_lossy())),
            "{restore}"
        );
        assert!(
            restore.contains(&shell_quote(&second.to_string_lossy())),
            "{restore}"
        );
        assert!(!restore.contains("missing"), "{restore}");
        assert!(restore.contains("relative"), "{restore}");
        assert_eq!(append_dropped_path_entries("echo hi", "", false), "echo hi");
        assert_eq!(
            append_dropped_path_entries("echo hi", &parent, true),
            "echo hi"
        );
        // A PATH reset by the login shell is repaired by the prelude when executed.
        let repaired = std::process::Command::new("bash")
            .args(["-c", &format!("PATH=/nonexistent\n{}", script)])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert!(repaired.status.success());
        let stdout = String::from_utf8_lossy(&repaired.stdout);
        assert_eq!(stdout.trim(), "hi");
    }

    #[test]
    fn terminal_temp_dir_prefers_configured_then_profile_cache() {
        let dir = tempfile::tempdir().unwrap();
        let configured = dir.path().join("scratch");
        std::fs::create_dir_all(&configured).unwrap();
        let profile = dir.path().join("profile");
        let resolved = resolve_terminal_temp_dir(&configured.to_string_lossy(), "local", &profile);
        assert_eq!(resolved, configured);

        // Missing/relative configured dirs fall through to the profile cache.
        let resolved = resolve_terminal_temp_dir(
            &dir.path().join("missing").to_string_lossy(),
            "local",
            &profile,
        );
        assert_eq!(resolved, profile.join("cache").join("terminal"));
        assert!(resolved.is_dir());

        // Remote backends keep `/tmp` inside the sandbox; relative config is ignored.
        let resolved = resolve_terminal_temp_dir("relative/path", "ssh", &profile);
        assert_eq!(resolved, PathBuf::from("/tmp"));
    }
}
