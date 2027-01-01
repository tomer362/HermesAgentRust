//! `hermes-tui`: bounded Ratatui/Crossterm terminal client for the Hermes
//! JSON-RPC gateway.
//!
//! Attach modes:
//! - `--url ws://host:port/...` (or `HERMES_TUI_GATEWAY_URL`) — WebSocket.
//! - `--stdio-command "<program> [args...]"` or `--stdio [program args...]` —
//!   spawn a newline-delimited JSON-RPC child process over its stdio.
//! - `--profile-root <dir> [--fixture <file>]` — run the in-tree `hermes-rpc`
//!   server in-process over an stdio duplex (useful without a separate daemon).

use std::future::Future;
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use crossterm::cursor::Show;
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use hermes_rpc::{RpcError, RpcServer};
use hermes_tui::app::{App, AppOptions, Effect, LocalAction, RequestTag};
use hermes_tui::client::CLIENT_DISCONNECTED;
use hermes_tui::program_status::{self, ProgramStatusTracker};
use hermes_tui::runtime::{ClientRuntime, RuntimeIntervals};
use hermes_tui::state::{self, TuiState};
use hermes_tui::transport::StdioFrameIo;
use hermes_tui::ui::render_app;
use hermes_tui::{
    ClientIncoming, ConnectionState, RpcClient, RpcConnection, SidecarPublisher, spawn_client,
    write_active_session_file,
};
use hermes_tui::{clipboard, editor, terminal as terminal_mod, terminal_setup};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use serde_json::{Value, json};
use tokio::sync::mpsc;

type ConnectorFuture = Pin<Box<dyn Future<Output = Result<RpcConnection, String>> + Send>>;
type Connector = Arc<dyn Fn() -> ConnectorFuture + Send + Sync>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

enum LoopMsg {
    Client {
        conn_id: u64,
        incoming: ClientIncoming,
    },
    Action {
        conn_id: u64,
        tag: RequestTag,
        result: Result<Value, RpcError>,
    },
    Reconnected {
        conn_id: u64,
        client: RpcClient,
        incoming: mpsc::UnboundedReceiver<ClientIncoming>,
    },
    ReconnectFailed {
        conn_id: u64,
        reason: String,
    },
    Terminal(Event),
    LocalNotice(String),
    RunEditor {
        initial: String,
    },
    ClipboardResult {
        result: Result<String, String>,
    },
    Quit,
}

struct EffectCtx {
    client: Option<RpcClient>,
    conn_id: u64,
    tx: mpsc::UnboundedSender<LoopMsg>,
    connector: Connector,
    next_conn_id: Arc<AtomicU64>,
    input_paused: Arc<AtomicBool>,
}

struct PausedGuard(Arc<AtomicBool>);

impl PausedGuard {
    fn new(flag: Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for PausedGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn with_terminal_suspended<T>(run: impl FnOnce() -> T) -> T {
    let _ = disable_raw_mode();
    let mut stdout = std::io::stdout();
    let _ = execute!(stdout, LeaveAlternateScreen, Show);
    let result = run();
    let _ = execute!(stdout, EnterAlternateScreen);
    let _ = enable_raw_mode();
    result
}

fn write_osc52_to_terminal(text: &str) -> Result<(), String> {
    let (tmux, screen) = clipboard::multiplexer_env(|key| std::env::var(key).ok());
    let sequence = clipboard::osc52_sequence_wrapped(text, tmux, screen);
    let mut stdout = std::io::stdout();
    stdout
        .write_all(sequence.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|error| error.to_string())
}

fn copy_to_clipboard(text: &str) -> Result<clipboard::ClipboardWriteOutcome, String> {
    let force = clipboard::force_osc52_env(|key| std::env::var(key).ok());
    clipboard::write_text_with_fallback(text, force, clipboard::write_text, write_osc52_to_terminal)
}

fn probe_terminal_colors(timeout: Duration) -> (Option<String>, Option<String>) {
    let (tmux, screen) = clipboard::multiplexer_env(|key| std::env::var(key).ok());
    let query = terminal_mod::osc_color_queries_wrapped(tmux, screen);
    let mut stdout = std::io::stdout();
    if stdout
        .write_all(query.as_bytes())
        .and_then(|_| stdout.flush())
        .is_err()
    {
        return (None, None);
    }
    let mut probe = terminal_mod::OscColorProbe::new(
        now_ms(),
        timeout.as_millis().min(u128::from(u64::MAX)) as u64,
    );
    let deadline = Instant::now() + timeout;
    let mut stdin = std::io::stdin();
    while !probe.is_complete() && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match event::poll(remaining.min(Duration::from_millis(25))) {
            Ok(true) => {
                let mut buffer = [0u8; 64];
                match stdin.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        probe.feed(&buffer[..read]);
                    }
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
    }
    (
        probe.background().map(str::to_owned),
        probe.foreground().map(str::to_owned),
    )
}

fn query_osc52_clipboard(timeout: Duration) -> Option<String> {
    let (tmux, screen) = clipboard::multiplexer_env(|key| std::env::var(key).ok());
    let query = clipboard::osc52_query_wrapped(tmux, screen);
    let mut stdout = std::io::stdout();
    stdout.write_all(query.as_bytes()).ok()?;
    stdout.flush().ok()?;
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut stdin = std::io::stdin();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match event::poll(remaining.min(Duration::from_millis(100))) {
            Ok(true) => {
                let mut byte = [0u8; 1];
                match stdin.read(&mut byte) {
                    Ok(1) => {
                        bytes.push(byte[0]);
                        if let Some(text) = clipboard::parse_osc52_response_bytes(&bytes) {
                            return Some(text);
                        }
                        if bytes.len() > 64 * 1024 {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            Ok(false) => {}
            Err(_) => break,
        }
    }
    clipboard::parse_osc52_response_bytes(&bytes)
}

fn read_clipboard_text() -> Result<String, String> {
    let env = |key: &str| std::env::var(key).ok();
    let remote = clipboard::remote_shell_env(env);
    let native = clipboard::read_text();
    if !remote
        && let Some(text) = native.as_ref()
        && clipboard::is_usable_clipboard_text(text)
    {
        return Ok(text.clone());
    }
    if let Some(text) = query_osc52_clipboard(Duration::from_millis(500))
        && clipboard::is_usable_clipboard_text(&text)
    {
        return Ok(text);
    }
    native.ok_or_else(|| "no usable text on clipboard".to_owned())
}

fn dispatch_effects(effects: Vec<Effect>, ctx: &EffectCtx) {
    for effect in effects {
        match effect {
            Effect::Request {
                tag,
                method,
                params,
            } => {
                let Some(client) = ctx.client.clone() else {
                    let _ = ctx.tx.send(LoopMsg::Action {
                        conn_id: ctx.conn_id,
                        tag,
                        result: Err(RpcError::new(CLIENT_DISCONNECTED, "not connected")),
                    });
                    continue;
                };
                let tx = ctx.tx.clone();
                let conn_id = ctx.conn_id;
                tokio::spawn(async move {
                    let result = match tokio::time::timeout(
                        REQUEST_TIMEOUT,
                        client.request(&method, params),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(RpcError::new(
                            CLIENT_DISCONNECTED,
                            format!("request timed out: {method}"),
                        )),
                    };
                    let _ = tx.send(LoopMsg::Action {
                        conn_id,
                        tag,
                        result,
                    });
                });
            }
            Effect::Respond { id, result } => {
                if let Some(client) = &ctx.client {
                    client.respond(id, result);
                }
            }
            Effect::RespondError { id, code, message } => {
                if let Some(client) = &ctx.client {
                    client.respond_error(id, code, message);
                }
            }
            Effect::Local { action } => {
                if let LocalAction::SaveState { dir, state } = action {
                    if let Err(error) = state.save(&dir) {
                        let _ = ctx
                            .tx
                            .send(LoopMsg::LocalNotice(format!("State save failed: {error}")));
                    }
                    continue;
                }
                let tx = ctx.tx.clone();
                let input_paused = Arc::clone(&ctx.input_paused);
                tokio::spawn(async move {
                    match action {
                        LocalAction::CopyText { text } => {
                            let message =
                                match tokio::task::spawn_blocking(move || copy_to_clipboard(&text))
                                    .await
                                {
                                    Ok(Ok(clipboard::ClipboardWriteOutcome::Native)) => {
                                        Some("Copied to clipboard.".to_owned())
                                    }
                                    Ok(Ok(clipboard::ClipboardWriteOutcome::Osc52)) => Some(
                                        "Sent OSC52 copy sequence (terminal support required)."
                                            .to_owned(),
                                    ),
                                    Ok(Err(error)) => Some(format!(
                                        "Clipboard copy failed: {error} (use /export instead)"
                                    )),
                                    Err(error) => Some(format!("Clipboard copy failed: {error}")),
                                };
                            if let Some(message) = message {
                                let _ = tx.send(LoopMsg::LocalNotice(message));
                            }
                        }
                        LocalAction::ReadClipboard => {
                            let result = tokio::task::spawn_blocking(move || {
                                let _paused = PausedGuard::new(input_paused);
                                read_clipboard_text()
                            })
                            .await
                            .unwrap_or_else(|error| Err(format!("clipboard task failed: {error}")));
                            let _ = tx.send(LoopMsg::ClipboardResult { result });
                        }
                        LocalAction::EditText { initial } => {
                            // Run the editor synchronously in the main loop so
                            // the ticker cannot repaint over the child process.
                            let _ = tx.send(LoopMsg::RunEditor { initial });
                        }
                        LocalAction::TerminalSetup { target } => {
                            let result = tokio::task::spawn_blocking(move || {
                                terminal_setup::configure_from_env(&target)
                            })
                            .await;
                            let message = match result {
                                Ok(result) if result.success && result.requires_restart => {
                                    format!(
                                        "{}\nrestart the IDE terminal for the new keybindings to take effect",
                                        result.message
                                    )
                                }
                                Ok(result) => result.message,
                                Err(error) => format!("terminal setup failed: {error}"),
                            };
                            let _ = tx.send(LoopMsg::LocalNotice(message));
                        }
                        LocalAction::WriteFile { path, content } => {
                            let target = path.clone();
                            let message = match tokio::task::spawn_blocking(move || {
                                state::write_text_file(std::path::Path::new(&path), &content)
                            })
                            .await
                            {
                                Ok(Ok(())) => Some(format!("Exported transcript to {target}.")),
                                Ok(Err(error)) => Some(format!("Export failed: {error}")),
                                Err(error) => Some(format!("Export failed: {error}")),
                            };
                            if let Some(message) = message {
                                let _ = tx.send(LoopMsg::LocalNotice(message));
                            }
                        }
                        LocalAction::WriteSaveFile { path, content } => {
                            let target = path.clone();
                            let message = match tokio::task::spawn_blocking(move || {
                                state::write_text_file(std::path::Path::new(&path), &content)
                            })
                            .await
                            {
                                Ok(Ok(())) => Some(format!("conversation saved to: {target}")),
                                Ok(Err(error)) => Some(format!("failed to save: {error}")),
                                Err(error) => Some(format!("failed to save: {error}")),
                            };
                            if let Some(message) = message {
                                let _ = tx.send(LoopMsg::LocalNotice(message));
                            }
                        }
                        LocalAction::SaveState { .. } => {}
                    }
                });
            }
            Effect::Quit => {
                let _ = ctx.tx.send(LoopMsg::Quit);
            }
            Effect::Reconnect { delay_ms } => {
                let tx = ctx.tx.clone();
                let connector = ctx.connector.clone();
                let conn_id = ctx.next_conn_id.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    match connector().await {
                        Ok(connection) => {
                            let _ = tx.send(LoopMsg::Reconnected {
                                conn_id,
                                client: connection.client,
                                incoming: connection.incoming,
                            });
                        }
                        Err(reason) => {
                            let _ = tx.send(LoopMsg::ReconnectFailed { conn_id, reason });
                        }
                    }
                });
            }
        }
    }
}

fn spawn_pump(
    mut incoming: mpsc::UnboundedReceiver<ClientIncoming>,
    conn_id: u64,
    tx: mpsc::UnboundedSender<LoopMsg>,
) {
    tokio::spawn(async move {
        while let Some(message) = incoming.recv().await {
            if tx
                .send(LoopMsg::Client {
                    conn_id,
                    incoming: message,
                })
                .is_err()
            {
                break;
            }
        }
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

struct TerminalGuard {
    defaults: terminal_mod::TerminalDefaults,
    program_status_reported: bool,
}

impl TerminalGuard {
    fn new() -> Self {
        Self {
            defaults: terminal_mod::TerminalDefaults::default(),
            program_status_reported: false,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = std::io::stdout();
        let mut sequence = String::new();
        if self.program_status_reported {
            sequence.push_str(program_status::PROGRAM_STATUS_CLEAR);
        }
        sequence.push_str(&self.defaults.reset_sequences());
        let _ = stdout.write_all(sequence.as_bytes());
        let _ = stdout.flush();
        let _ = execute!(stdout, LeaveAlternateScreen, DisableBracketedPaste, Show);
    }
}

fn paint_terminal_defaults(guard: &mut TerminalGuard, app: &App) {
    let (background, foreground) =
        hermes_tui::theme::terminal_defaults_for(&app.theme, app.skin.as_ref());
    let sequence = guard.defaults.paint(
        background.as_deref().unwrap_or_default(),
        foreground.as_deref().unwrap_or_default(),
    );
    if !sequence.is_empty() {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(sequence.as_bytes());
        let _ = stdout.flush();
    }
}

fn sync_program_status(
    app: &App,
    guard: &mut TerminalGuard,
    tracker: &mut ProgramStatusTracker,
    enabled: bool,
    now_ms: u64,
) {
    if !enabled {
        return;
    }
    tracker.observe(app.program_status().encode(), now_ms);
    if let Some(sequence) = tracker.poll(now_ms) {
        let mut stdout = std::io::stdout();
        if stdout
            .write_all(sequence.as_bytes())
            .and_then(|_| stdout.flush())
            .is_ok()
        {
            guard.program_status_reported = true;
        }
    }
}

fn program_status_enabled() -> bool {
    let env_enabled = std::env::var("HERMES_TUI_PROGRAM_STATUS")
        .ok()
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(true);
    env_enabled && std::io::stdout().is_terminal()
}

struct Cli {
    url: Option<String>,
    stdio_command: Option<(String, Vec<String>)>,
    profile_root: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    fixture: Option<PathBuf>,
    session: Option<String>,
    title: Option<String>,
    auto_resume_recent: Option<bool>,
    help: bool,
}

fn parse_args() -> anyhow::Result<Cli> {
    let mut cli = Cli {
        url: std::env::var("HERMES_TUI_GATEWAY_URL")
            .ok()
            .map(|url| url.trim().to_owned())
            .filter(|url| !url.is_empty()),
        stdio_command: None,
        profile_root: None,
        state_dir: None,
        fixture: None,
        session: None,
        title: None,
        auto_resume_recent: None,
        help: false,
    };
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].clone();
        let mut next_value = |flag: &str| -> anyhow::Result<String> {
            index += 1;
            args.get(index)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                cli.help = true;
            }
            "--url" | "--ws" => {
                cli.url = Some(next_value(&arg)?);
            }
            "--stdio-command" => {
                let value = next_value(&arg)?;
                let mut parts = value.split_whitespace();
                let program = parts
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--stdio-command cannot be empty"))?
                    .to_owned();
                cli.stdio_command = Some((program, parts.map(str::to_owned).collect()));
            }
            "--stdio" => {
                let rest = args.split_off(index + 1);
                let mut parts = rest.into_iter();
                let program = parts
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--stdio requires a program"))?;
                cli.stdio_command = Some((program, parts.collect()));
                break;
            }
            "--profile-root" => {
                cli.profile_root = Some(PathBuf::from(next_value(&arg)?));
            }
            "--state-dir" => {
                cli.state_dir = Some(PathBuf::from(next_value(&arg)?));
            }
            "--fixture" => {
                cli.fixture = Some(PathBuf::from(next_value(&arg)?));
            }
            "--session" | "--resume" => {
                cli.session = Some(next_value(&arg)?);
            }
            "--title" => {
                cli.title = Some(next_value(&arg)?);
            }
            "--auto-resume-recent" => {
                cli.auto_resume_recent = Some(true);
            }
            "--no-auto-resume-recent" => {
                cli.auto_resume_recent = Some(false);
            }
            other => {
                return Err(anyhow::anyhow!("unknown argument: {other}"));
            }
        }
        index += 1;
    }
    Ok(cli)
}

fn usage() -> &'static str {
    "hermes-tui — Ratatui terminal client for the Hermes JSON-RPC gateway\n\n\
     USAGE:\n  \
       hermes-tui --url ws://127.0.0.1:PORT/... [--session ID] [--title TITLE]\n  \
       hermes-tui --stdio-command \"<program> [args...]\" [options]\n  \
       hermes-tui --stdio <program> [args...]\n  \
       hermes-tui --profile-root <dir> [--fixture model.json] [options]\n\n\
     The HERMES_TUI_GATEWAY_URL environment variable supplies --url when set.\n\
     --auto-resume-recent / HERMES_TUI_AUTO_RESUME_RECENT=1 resumes the most\n\
     recent stored session at startup (default asks the gateway config\n\
     display.tui_auto_resume_recent; /recent does it on demand).\n\
     Persistent theme/queue state lives under --state-dir, --profile-root,\n\
     HERMES_HOME or ~/.hermes (tui-state.json).\n\
     Keys: Enter send · Shift+Enter/Alt+Enter/Ctrl+J newline · Tab complete ·\n\
     Ctrl+F search · Ctrl+O models · Ctrl+X sessions · /help commands ·\n\
     /resume sessions · /terminal-setup IDE keybindings · Ctrl+C interrupt/clear/exit · Ctrl+D exit\n"
}

fn build_connector(cli: &Cli) -> anyhow::Result<Connector> {
    if let Some(url) = cli.url.clone() {
        return Ok(Arc::new(move || {
            let url = url.clone();
            Box::pin(async move {
                let io = hermes_tui::connect_websocket(&url)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(spawn_client(io))
            })
        }));
    }
    if let Some((program, args)) = cli.stdio_command.clone() {
        return Ok(Arc::new(move || {
            let program = program.clone();
            let args = args.clone();
            Box::pin(async move {
                let io = hermes_tui::ChildStdioIo::spawn(&program, &args)
                    .map_err(|error| error.to_string())?;
                Ok(spawn_client(Box::new(io)))
            })
        }));
    }
    if let Some(root) = cli.profile_root.clone() {
        let server = if let Some(fixture) = cli.fixture.clone() {
            RpcServer::with_fixture(root, fixture)
        } else {
            RpcServer::with_profile_backend(root)
        };
        return Ok(Arc::new(move || {
            let server = server.clone();
            Box::pin(async move {
                let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
                let (server_read, server_write) = tokio::io::split(server_io);
                tokio::spawn(async move {
                    let _ = hermes_rpc::serve_stdio(server, server_read, server_write).await;
                });
                let (client_read, client_write) = tokio::io::split(client_io);
                let io = StdioFrameIo::new(client_read, client_write);
                Ok(spawn_client(Box::new(io)))
            })
        }));
    }
    Err(anyhow::anyhow!(
        "no gateway endpoint: pass --url, --stdio-command, --stdio or --profile-root (or set HERMES_TUI_GATEWAY_URL)"
    ))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = parse_args()?;
    if cli.help {
        print!("{}", usage());
        return Ok(());
    }
    if let Some(root) = cli.profile_root.as_deref() {
        hermes_config::security_posture::log_startup_security_warnings_to_agent_log(root, false);
    }
    let connector = match build_connector(&cli) {
        Ok(connector) => connector,
        Err(error) => {
            eprint!("{error}\n\n{}", usage());
            std::process::exit(2);
        }
    };

    {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(terminal_mod::TERMINAL_MODE_RESET.as_bytes());
        let _ = stdout.flush();
    }
    enable_raw_mode().context("enable terminal raw mode")?;
    let mut guard = TerminalGuard::new();
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)
        .context("enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("create terminal")?;
    terminal.clear().context("clear terminal")?;

    let color_probe = if std::io::stdout().is_terminal() {
        probe_terminal_colors(Duration::from_millis(
            terminal_mod::OSC_COLOR_PROBE_TIMEOUT_MS,
        ))
    } else {
        (None, None)
    };

    let (tx, mut rx) = mpsc::unbounded_channel::<LoopMsg>();
    let stop_input = Arc::new(AtomicBool::new(false));
    let input_paused = Arc::new(AtomicBool::new(false));
    let input_tx = tx.clone();
    let input_stop = Arc::clone(&stop_input);
    let input_pause = Arc::clone(&input_paused);
    let input_thread = std::thread::spawn(move || {
        while !input_stop.load(Ordering::Relaxed) {
            if input_pause.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(event) => {
                        if let Event::Key(key) = &event
                            && key.kind == KeyEventKind::Release
                        {
                            continue;
                        }
                        if input_tx.send(LoopMsg::Terminal(event)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    let env_nonempty = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let initial_session = cli
        .session
        .clone()
        .or_else(|| env_nonempty("HERMES_TUI_RESUME"));
    let initial_cwd = env_nonempty("HERMES_TUI_CWD").or_else(|| env_nonempty("HERMES_CWD"));
    let marker_path = env_nonempty("HERMES_TUI_ACTIVE_SESSION_FILE").map(PathBuf::from);
    let sidecar = SidecarPublisher::from_env();
    let mut last_marker: Option<String> = None;
    let state_root = state::resolve_state_dir(
        cli.state_dir.as_deref().or(cli.profile_root.as_deref()),
        |key| std::env::var(key).ok(),
    );
    let initial_state = state_root
        .as_deref()
        .map(TuiState::load)
        .unwrap_or_default();
    let initial_theme = hermes_tui::theme::env_theme_override(|key| std::env::var(key).ok());
    let theme_env_pinned = initial_theme.is_some();
    let env_auto_resume = std::env::var("HERMES_TUI_AUTO_RESUME_RECENT")
        .ok()
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "1" | "true" | "on" | "yes" => Some(true),
            _ => Some(false),
        });
    let auto_resume_recent = cli.auto_resume_recent.or(env_auto_resume);
    let mut app = App::with_options(AppOptions {
        initial_session,
        initial_title: cli.title.clone(),
        initial_cwd,
        auto_create: true,
        initial_state,
        initial_theme,
        state_dir: state_root,
        theme_env_pinned,
        auto_resume_recent,
    });
    app.apply_terminal_color_probe(color_probe.0, color_probe.1);
    for hint in terminal_setup::terminal_parity_hints_for_env() {
        app.append_system(hint.message);
    }
    let mut client_runtime = ClientRuntime::with_intervals(now_ms(), RuntimeIntervals::default());
    let mut program_status_tracker =
        ProgramStatusTracker::new(program_status::PROGRAM_STATUS_SETTLE_MS);
    let program_status_enabled = program_status_enabled();
    let next_conn_id = Arc::new(AtomicU64::new(1));
    let mut current_conn = 0u64;
    let mut client: Option<RpcClient> = None;

    match connector().await {
        Ok(connection) => {
            let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
            current_conn = conn_id;
            client = Some(connection.client.clone());
            spawn_pump(connection.incoming, conn_id, tx.clone());
            let ctx = EffectCtx {
                client: client.clone(),
                conn_id,
                tx: tx.clone(),
                connector: Arc::clone(&connector),
                next_conn_id: Arc::clone(&next_conn_id),
                input_paused: Arc::clone(&input_paused),
            };
            dispatch_effects(app.on_connected(now_ms()), &ctx);
        }
        Err(reason) => {
            let ctx = EffectCtx {
                client: None,
                conn_id: 0,
                tx: tx.clone(),
                connector: Arc::clone(&connector),
                next_conn_id: Arc::clone(&next_conn_id),
                input_paused: Arc::clone(&input_paused),
            };
            dispatch_effects(app.on_connect_failed(&reason, now_ms()), &ctx);
        }
    }

    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            message = rx.recv() => {
                let Some(message) = message else { break; };
                match message {
                    LoopMsg::Quit => break,
                    LoopMsg::LocalNotice(message) => {
                        app.append_system(message.clone());
                        app.set_notice(message);
                    }
                    LoopMsg::Terminal(event) => {
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id: current_conn,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                            input_paused: Arc::clone(&input_paused),
                        };
                        match event {
                            Event::Key(key) => {
                                dispatch_effects(app.handle_key(key), &ctx);
                            }
                            Event::Paste(text) => {
                                dispatch_effects(app.handle_paste_text(&text), &ctx);
                            }
                            _ => {}
                        }
                    }
                    LoopMsg::RunEditor { initial } => {
                        let result = {
                            let _paused = PausedGuard::new(Arc::clone(&input_paused));
                            with_terminal_suspended(|| editor::edit_text(&initial))
                        };
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id: current_conn,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                            input_paused: Arc::clone(&input_paused),
                        };
                        let _ = terminal.clear();
                        dispatch_effects(app.on_editor_result(&initial, result), &ctx);
                    }
                    LoopMsg::ClipboardResult { result } => {
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id: current_conn,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                            input_paused: Arc::clone(&input_paused),
                        };
                        dispatch_effects(app.on_clipboard_result(result), &ctx);
                    }
                    LoopMsg::Client { conn_id, incoming } => {
                        if conn_id != current_conn {
                            continue;
                        }
                        let effects = match incoming {
                            ClientIncoming::Event(params) => {
                                sidecar.publish_event(&params);
                                app.on_event_params(&params)
                            }
                            ClientIncoming::ServerRequest { id, method, params } => {
                                app.on_server_request(id, &method, &params)
                            }
                            ClientIncoming::ProtocolError(message) => app.on_protocol_error(&message),
                            ClientIncoming::Disconnected(reason) => {
                                client = None;
                                app.on_disconnected(&reason, now_ms())
                            }
                        };
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id: current_conn,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                                input_paused: Arc::clone(&input_paused),
                        };
                        dispatch_effects(effects, &ctx);
                    }
                    LoopMsg::Action { conn_id, tag, result } => {
                        if conn_id != current_conn {
                            continue;
                        }
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                                input_paused: Arc::clone(&input_paused),
                        };
                        dispatch_effects(app.on_response(tag, result), &ctx);
                    }
                    LoopMsg::Reconnected { conn_id, client: new_client, incoming } => {
                        if conn_id <= current_conn {
                            new_client.close();
                            continue;
                        }
                        current_conn = conn_id;
                        client = Some(new_client.clone());
                        spawn_pump(incoming, conn_id, tx.clone());
                        let ctx = EffectCtx {
                            client: Some(new_client),
                            conn_id,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                                input_paused: Arc::clone(&input_paused),
                        };
                        dispatch_effects(app.on_connected(now_ms()), &ctx);
                    }
                    LoopMsg::ReconnectFailed { conn_id, reason } => {
                        if conn_id <= current_conn {
                            continue;
                        }
                        let ctx = EffectCtx {
                            client: client.clone(),
                            conn_id: current_conn,
                            tx: tx.clone(),
                            connector: Arc::clone(&connector),
                            next_conn_id: Arc::clone(&next_conn_id),
                                input_paused: Arc::clone(&input_paused),
                        };
                        dispatch_effects(app.on_reconnect_failed(&reason, now_ms()), &ctx);
                    }
                }
            }
            _ = ticker.tick() => {
                let now = now_ms();
                let tick = client_runtime.on_tick(now);
                if tick.heartbeat
                    && matches!(app.connection, ConnectionState::Connected)
                    && let Some(active) = client.clone()
                {
                    tokio::spawn(async move {
                        let _ = active.request("gateway.ping", json!({})).await;
                    });
                }
                let mut effects = app.on_tick(now);
                if tick.mcp_poll {
                    effects.extend(app.poll_mcp_interactive());
                }
                if !effects.is_empty() {
                    let ctx = EffectCtx {
                        client: client.clone(),
                        conn_id: current_conn,
                        tx: tx.clone(),
                        connector: Arc::clone(&connector),
                        next_conn_id: Arc::clone(&next_conn_id),
                        input_paused: Arc::clone(&input_paused),
                    };
                    dispatch_effects(effects, &ctx);
                }
            }
        }
        let now = now_ms();
        paint_terminal_defaults(&mut guard, &app);
        sync_program_status(
            &app,
            &mut guard,
            &mut program_status_tracker,
            program_status_enabled,
            now,
        );
        if let Some(path) = marker_path.as_deref()
            && let Some(session_id) = app
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|session_id| !session_id.is_empty())
            && last_marker.as_deref() != Some(session_id)
        {
            let _ = write_active_session_file(path, session_id);
            last_marker = Some(session_id.to_owned());
        }
        terminal
            .draw(|frame| render_app(frame, &app))
            .context("draw terminal frame")?;
    }

    stop_input.store(true, Ordering::Relaxed);
    let _ = input_thread.join();
    if let Some(active) = client.take() {
        active.close();
    }
    Ok(())
}
