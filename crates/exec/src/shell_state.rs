//! Bash session snapshots and per-command wrappers (upstream
//! `terminal_backends/environment_session_env.py`).
//!
//! A login-shell bootstrap captures exported env, functions and aliases into a private snapshot
//! file; each command sources that snapshot, runs in the session cwd, re-dumps env (unless
//! `persistent_shell` is off) and emits control lines for the final cwd and `PIPESTATUS`.

use std::sync::atomic::{AtomicBool, Ordering};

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
    ready: AtomicBool,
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
            ready: AtomicBool::new(false),
        }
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
        format!(
            "umask 077\n\
             __hermes_snap_tmp=$(mktemp {tmp}) || exit 1\n\
             {{ ( unset ${{!HERMES_SESSION_*}} ${{!HERMES_CRON_AUTO_DELIVER_*}} AI_AGENT HERMES_AGENT \
             HERMES_DELEGATED_CHILD_CONTEXT HERMES_CRON_SESSION ${{!HERMES_RPC_*}} HERMES_KERNEL_DIR \
             HERMES_UI_SESSION_ID 2>/dev/null; builtin export -n SHELLOPTS BASHOPTS 2>/dev/null; \
             export -p; ) || true; }} >| \"$__hermes_snap_tmp\"\n\
             __hermes_fns=$(declare -F | awk '{{print $3}}' | grep -vE '^_[^_]') || true\n\
             [ -n \"$__hermes_fns\" ] && declare -f $__hermes_fns >> \"$__hermes_snap_tmp\" 2>/dev/null || true\n\
             alias -p >> \"$__hermes_snap_tmp\"\n\
             echo 'shopt -s expand_aliases' >> \"$__hermes_snap_tmp\"\n\
             echo 'set +e' >> \"$__hermes_snap_tmp\"\n\
             echo 'set +u' >> \"$__hermes_snap_tmp\"\n\
             mv -f \"$__hermes_snap_tmp\" {snap} || rm -f \"$__hermes_snap_tmp\"\n\
             builtin cd -- {cwd_q} 2>/dev/null || true\n\
             printf '\\n{marker}%s{marker}\\n' \"$(pwd -P)\"\n"
        )
    }

    /// Per-command bash script: source snapshot, cd, run, re-dump env, emit control lines.
    pub fn wrap_command(&self, command: &str, cwd: &str, cwd_fallback: bool) -> String {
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
            let dump = self.export_dump_script("\"$__hermes_snap_tmp\"");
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
        parts.join("\n")
    }

    fn export_dump_script(&self, target: &str) -> String {
        format!(
            "{{ ( unset ${{!HERMES_SESSION_*}} ${{!HERMES_CRON_AUTO_DELIVER_*}} AI_AGENT HERMES_AGENT \
             HERMES_DELEGATED_CHILD_CONTEXT HERMES_CRON_SESSION ${{!HERMES_RPC_*}} HERMES_KERNEL_DIR \
             HERMES_UI_SESSION_ID 2>/dev/null; builtin export -n SHELLOPTS BASHOPTS 2>/dev/null; \
             export -p; ) || true; }} >| {target}"
        )
    }

    /// Parse and strip the wrapper's cwd / pipeline-status control lines from command output.
    pub fn parse_output(&self, output: &str) -> ParsedOutput {
        let mut parsed = ParsedOutput {
            output: output.to_owned(),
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
}
