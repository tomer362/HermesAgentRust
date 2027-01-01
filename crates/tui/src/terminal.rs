//! Terminal mode/color integration primitives.
//!
//! Mirrors the bounded pure subset of upstream `ui-tui/src/lib/terminalModes.ts`
//! and `ui-tui/src/lib/forceTruecolor.ts` that a Ratatui/Crossterm client can
//! emit safely: the full mode reset (including DEC mouse tracking, focus,
//! bracketed paste, alternate screen, kitty keyboard, modifyOtherKeys and
//! cursor visibility), OSC 10/11 terminal default foreground/background paint
//! slots with restore-on-exit provenance, native frame clearing, and the
//! Apple Terminal truecolor downgrade policy.

/// One synchronous reset that leaves every terminal mode a crashed or killed
/// TUI could have enabled. Includes alternate-screen leave and cursor show.
pub const TERMINAL_MODE_RESET: &str = concat!(
    "\x1b[0'z",    // DEC locator reporting
    "\x1b[0'{",    // selectable locator events
    "\x1b[?2029l", // passive mouse
    "\x1b[?1016l", // SGR-pixels mouse
    "\x1b[?1015l", // urxvt decimal mouse
    "\x1b[?1006l", // SGR mouse
    "\x1b[?1005l", // UTF-8 extended mouse
    "\x1b[?1003l", // any-motion mouse
    "\x1b[?1002l", // button-motion mouse
    "\x1b[?1001l", // highlight mouse
    "\x1b[?1000l", // click mouse
    "\x1b[?9l",    // X10 mouse
    "\x1b[?1004l", // focus events
    "\x1b[?2004l", // bracketed paste
    "\x1b[?1049l", // alternate screen
    "\x1b[<u",     // kitty keyboard
    "\x1b[>4m",    // modifyOtherKeys
    "\x1b[0m",     // attributes
    "\x1b[?25h",   // cursor visible
);

/// Native frame clear used when a TUI leaves its frame in the primary
/// buffer (upstream `clearNativeTuiFrame`).
pub const CLEAR_FRAME_SEQUENCE: &str = "\x1b[2J\x1b[H";

/// True when `hex` is a paintable default (`#RRGGBB`, exactly six hex digits).
/// OSC 10/11 only speak this shape; shorter `#RGB` tokens are not painted.
pub fn is_paintable_hex(hex: &str) -> bool {
    let bytes = hex.as_bytes();
    bytes.len() == 7 && bytes[0] == b'#' && bytes[1..].iter().all(|byte| byte.is_ascii_hexdigit())
}

/// One OSC 10 (foreground) or OSC 11 (background) default slot with
/// provenance. `set` paints only paintable hex and clears back to the
/// terminal's own default when a later skin drops the color; `restore`
/// sequences are emitted on exit only for slots that were painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalDefaultSlot {
    osc: u8,
    painted: bool,
}

impl TerminalDefaultSlot {
    pub fn new(osc: u8) -> Self {
        Self {
            osc,
            painted: false,
        }
    }

    pub fn is_painted(&self) -> bool {
        self.painted
    }

    /// Returns the escape sequence to write, or `None` when nothing changes.
    pub fn set(&mut self, hex: &str) -> Option<String> {
        if is_paintable_hex(hex) {
            self.painted = true;
            Some(format!("\x1b]{};{hex}\x07", self.osc))
        } else if self.painted {
            self.painted = false;
            Some(self.restore_sequence())
        } else {
            None
        }
    }

    fn restore_sequence(&self) -> String {
        format!("\x1b]1{}\x07", self.osc)
    }

    pub fn restore_if_painted(&self) -> String {
        if self.painted {
            self.restore_sequence()
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalDefaults {
    pub foreground: TerminalDefaultSlot,
    pub background: TerminalDefaultSlot,
}

impl Default for TerminalDefaults {
    fn default() -> Self {
        Self {
            foreground: TerminalDefaultSlot::new(10),
            background: TerminalDefaultSlot::new(11),
        }
    }
}

impl TerminalDefaults {
    /// Paint (or clear) both defaults. The foreground is only painted while a
    /// paintable background is active, matching upstream
    /// `paintTerminalDefaults` so opt-in stays intact. Returns the sequences to
    /// write (empty when unchanged).
    pub fn paint(&mut self, background: &str, foreground: &str) -> String {
        let mut out = String::new();
        if let Some(seq) = self.background.set(background) {
            out.push_str(&seq);
        }
        let foreground = if is_paintable_hex(background) {
            foreground
        } else {
            ""
        };
        if let Some(seq) = self.foreground.set(foreground) {
            out.push_str(&seq);
        }
        out
    }

    /// Restore only the slots this client painted, appended to the mode reset.
    pub fn reset_sequences(&self) -> String {
        format!(
            "{TERMINAL_MODE_RESET}{}{}",
            self.foreground.restore_if_painted(),
            self.background.restore_if_painted()
        )
    }
}

/// Natural-frame clear; callers gate on whether the output is a TTY.
pub fn clear_native_frame_sequence(tty: bool) -> Option<&'static str> {
    tty.then_some(CLEAR_FRAME_SEQUENCE)
}

/// Bounded timeout for live OSC 10/11 color probes (injectable clock seam).
pub const OSC_COLOR_PROBE_TIMEOUT_MS: u64 = 150;

/// OSC 10 (foreground) / OSC 11 (background) query sequence, BEL-terminated.
pub fn osc_color_query(osc: u8) -> String {
    format!("\x1b]{osc};?\x07")
}

/// Both startup color queries in one write (upstream App.tsx startup batch).
pub fn osc_color_queries() -> String {
    format!("{}{}", osc_color_query(10), osc_color_query(11))
}

/// Both queries wrapped for tmux/screen DCS passthrough when active.
pub fn osc_color_queries_wrapped(tmux: bool, screen: bool) -> String {
    crate::clipboard::wrap_osc_sequence(&osc_color_queries(), tmux, screen)
}

fn scale_osc_channel(component: &str) -> Option<u8> {
    if component.is_empty()
        || component.len() > 4
        || !component.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return None;
    }
    let value = u32::from_str_radix(component, 16).ok()?;
    let max = 16u32.pow(component.len() as u32) - 1;
    Some(((value as f64 / max as f64) * 255.0).round() as u8)
}

/// Parse an OSC 10/11 color reply payload into `#rrggbb` (upstream
/// `parseOscColor`): `rgb:`/`rgba:` with 1-4 hex digits per channel (alpha
/// ignored), or plain `#rgb`/`rgb`/`rrggbb`/`rrrrggggbbbb` forms.
pub fn parse_osc_color(data: &str) -> Option<String> {
    let value = data.trim().to_ascii_lowercase();
    if let Some(rest) = value
        .strip_prefix("rgba:")
        .or_else(|| value.strip_prefix("rgb:"))
    {
        let parts: Vec<&str> = rest.split('/').collect();
        if !(3..=4).contains(&parts.len()) {
            return None;
        }
        if let Some(alpha) = parts.get(3)
            && (alpha.is_empty()
                || alpha.len() > 4
                || !alpha.chars().all(|ch| ch.is_ascii_hexdigit()))
        {
            return None;
        }
        let r = scale_osc_channel(parts[0])?;
        let g = scale_osc_channel(parts[1])?;
        let b = scale_osc_channel(parts[2])?;
        return Some(format!("#{r:02x}{g:02x}{b:02x}"));
    }
    let hex = value.strip_prefix('#').unwrap_or(&value);
    if !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let chars: Vec<char> = hex.chars().collect();
            Some(format!(
                "#{}{}{}{}{}{}",
                chars[0], chars[0], chars[1], chars[1], chars[2], chars[2]
            ))
        }
        6 => Some(format!("#{hex}")),
        12 => Some(format!("#{}{}{}", &hex[0..2], &hex[4..6], &hex[8..10])),
        _ => None,
    }
}

fn srgb_channel_luminance(channel: u8) -> f64 {
    let normalized = f64::from(channel) / 255.0;
    if normalized <= 0.03928 {
        normalized / 12.92
    } else {
        ((normalized + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG relative luminance for a `#rgb`/`#rrggbb` color, `None` when unparseable.
pub fn relative_luminance_hex(color: &str) -> Option<f64> {
    let normalized = parse_osc_color(color)?;
    let bytes = normalized.as_bytes();
    let parse = |range: std::ops::Range<usize>| -> Option<u8> {
        std::str::from_utf8(bytes.get(range)?)
            .ok()
            .and_then(|text| u8::from_str_radix(text, 16).ok())
    };
    let r = parse(1..3)?;
    let g = parse(3..5)?;
    let b = parse(5..7)?;
    Some(
        0.2126 * srgb_channel_luminance(r)
            + 0.7152 * srgb_channel_luminance(g)
            + 0.0722 * srgb_channel_luminance(b),
    )
}

/// Infer the terminal's polarity from its reported OSC 10 foreground
/// (upstream `polarityBackgroundFromForeground`): transparent profiles
/// misreport the background as pure black while reporting the theme's real
/// foreground. Mid-gray and unset-default fingerprints return `None`.
pub fn polarity_background_from_foreground(hex: &str) -> Option<&'static str> {
    let normalized = parse_osc_color(hex)?;
    if normalized == "#000000" || normalized == "#ffffff" {
        return None;
    }
    let luminance = relative_luminance_hex(&normalized)?;
    if luminance >= 0.45 {
        Some("#1e1e1e")
    } else if luminance <= 0.2 {
        Some("#ffffff")
    } else {
        None
    }
}

/// Streaming OSC 10/11 probe with first-writer-wins slots and an injectable
/// deadline (no wall-clock reads inside the state machine).
#[derive(Clone, Debug)]
pub struct OscColorProbe {
    buffer: Vec<u8>,
    deadline_ms: u64,
    timeout_ms: u64,
    background: Option<String>,
    foreground: Option<String>,
}

impl OscColorProbe {
    pub fn new(now_ms: u64, timeout_ms: u64) -> Self {
        Self {
            buffer: Vec::new(),
            deadline_ms: now_ms.saturating_add(timeout_ms),
            timeout_ms,
            background: None,
            foreground: None,
        }
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn deadline_ms(&self) -> u64 {
        self.deadline_ms
    }

    pub fn expired(&self, now_ms: u64) -> bool {
        now_ms >= self.deadline_ms
    }

    pub fn is_complete(&self) -> bool {
        self.background.is_some() && self.foreground.is_some()
    }

    pub fn background(&self) -> Option<&str> {
        self.background.as_deref()
    }

    pub fn foreground(&self) -> Option<&str> {
        self.foreground.as_deref()
    }

    /// Feed terminal bytes and extract completed OSC 10/11 replies (BEL or ST
    /// terminated). Non-color OSC/CSI sequences and interleaved keystroke text
    /// are ignored; a partial sequence is retained across calls.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<(u8, String)> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() > 8192 {
            let keep_from = self.buffer.len().saturating_sub(4096);
            self.buffer.drain(..keep_from);
        }
        let mut replies = Vec::new();
        loop {
            let Some(start) = self.buffer.windows(2).position(|window| window == b"\x1b]") else {
                // Keep a trailing ESC: it may be the first byte of a split OSC.
                if self.buffer.last() == Some(&0x1b) {
                    self.buffer.drain(..self.buffer.len().saturating_sub(1));
                } else {
                    self.buffer.clear();
                }
                break;
            };
            if start > 0 {
                self.buffer.drain(..start);
            }
            let body_start = 2;
            let terminator =
                self.buffer[body_start..]
                    .iter()
                    .enumerate()
                    .find_map(|(index, byte)| {
                        if *byte == 0x07 {
                            Some((body_start + index, 1usize))
                        } else if *byte == 0x1b
                            && self.buffer.get(body_start + index + 1) == Some(&b'\\')
                        {
                            Some((body_start + index, 2usize))
                        } else {
                            None
                        }
                    });
            let Some((end, term_len)) = terminator else {
                break;
            };
            let body = String::from_utf8_lossy(&self.buffer[body_start..end]).into_owned();
            self.buffer.drain(..end + term_len);
            let Some((code, payload)) = body.split_once(';') else {
                continue;
            };
            let osc = match code {
                "10" => 10u8,
                "11" => 11u8,
                _ => continue,
            };
            let Some(color) = parse_osc_color(payload) else {
                continue;
            };
            let slot = if osc == 10 {
                &mut self.foreground
            } else {
                &mut self.background
            };
            if slot.is_none() {
                *slot = Some(color.clone());
                replies.push((osc, color));
            }
        }
        replies
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TruecolorEnvPlan {
    pub set_colorterm_truecolor: bool,
    pub set_force_color_3: bool,
    pub remove_colorterm: bool,
    pub remove_force_color: bool,
}

fn env_trimmed(env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).map(|value| value.trim().to_owned())
}

fn true_word(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn false_word(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Upstream `shouldForceTruecolor`: explicit `HERMES_TUI_TRUECOLOR=1` opts
/// in unless `NO_COLOR` is present or the override is false.
pub fn should_force_truecolor(env: impl Fn(&str) -> Option<String>) -> bool {
    let override_value = env_trimmed(&env, "HERMES_TUI_TRUECOLOR").unwrap_or_default();
    if false_word(&override_value) || env("NO_COLOR").is_some() {
        return false;
    }
    true_word(&override_value)
}

fn apple_terminal(env: &impl Fn(&str) -> Option<String>) -> bool {
    env_trimmed(env, "TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
}

fn advertised_truecolor(env: &impl Fn(&str) -> Option<String>) -> bool {
    let colorterm = env_trimmed(env, "COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let force_color = env_trimmed(env, "FORCE_COLOR").unwrap_or_default();
    colorterm == "truecolor" || colorterm == "24bit" || force_color == "3"
}

/// True when Terminal.app advertises truecolor but the user did not opt in to
/// `HERMES_TUI_TRUECOLOR`; such sessions use the safer non-RGB path.
pub fn should_downgrade_apple_terminal_truecolor(env: impl Fn(&str) -> Option<String>) -> bool {
    if !apple_terminal(&env) {
        return false;
    }
    if should_force_truecolor(&env) {
        return false;
    }
    advertised_truecolor(&env)
}

/// Pure environment plan mirroring upstream `forceTruecolor.ts`. The binary
/// does not mutate process environment (Rust 2024 marks `set_var` unsafe and
/// this crate forbids unsafe), so the plan is exposed for embedders/tests and
/// callers that want to adjust child-process environments before spawn.
pub fn plan_truecolor_env(env: impl Fn(&str) -> Option<String>) -> TruecolorEnvPlan {
    let mut plan = TruecolorEnvPlan::default();
    if should_force_truecolor(&env) {
        let colorterm = env("COLORTERM").unwrap_or_default();
        if colorterm.is_empty() {
            plan.set_colorterm_truecolor = true;
        }
        plan.set_force_color_3 = true;
    } else if should_downgrade_apple_terminal_truecolor(&env) {
        plan.remove_colorterm = env("COLORTERM").is_some();
        plan.remove_force_color = env_trimmed(&env, "FORCE_COLOR").as_deref() == Some("3");
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn reset_sequence_disarms_mouse_focus_paste_keyboard_and_cursor() {
        for mode in [
            "\x1b[?1006l",
            "\x1b[?1003l",
            "\x1b[?1002l",
            "\x1b[?1000l",
            "\x1b[?1004l",
            "\x1b[?2004l",
            "\x1b[?1049l",
            "\x1b[<u",
            "\x1b[>4m",
            "\x1b[?25h",
        ] {
            assert!(TERMINAL_MODE_RESET.contains(mode), "{mode:?}");
        }
        assert_eq!(clear_native_frame_sequence(true), Some("\x1b[2J\x1b[H"));
        assert_eq!(clear_native_frame_sequence(false), None);
    }

    #[test]
    fn default_color_slots_paint_clear_and_restore_only_when_painted() {
        let mut defaults = TerminalDefaults::default();
        assert!(!defaults.reset_sequences().contains("\x1b]110\x07"));
        assert!(!defaults.reset_sequences().contains("\x1b]111\x07"));
        assert_eq!(defaults.paint("#08201F", "teal"), "\x1b]11;#08201F\x07");
        assert!(defaults.reset_sequences().contains("\x1b]111\x07"));
        assert!(!defaults.reset_sequences().contains("\x1b]110\x07"));

        assert_eq!(
            defaults.paint("#101010", "#fff8dc"),
            "\x1b]11;#101010\x07\x1b]10;#fff8dc\x07"
        );
        let reset = defaults.reset_sequences();
        assert!(reset.contains("\x1b]110\x07"));
        assert!(reset.contains("\x1b]111\x07"));

        // Dropping the background clears both slots; the next reset has no restores.
        assert_eq!(defaults.paint("", "#123456"), "\x1b]111\x07\x1b]110\x07");
        let reset = defaults.reset_sequences();
        assert!(!reset.contains("\x1b]110\x07"));
        assert!(!reset.contains("\x1b]111\x07"));
    }

    #[test]
    fn paintable_hex_requires_exact_six_digit_hashed_form() {
        assert!(is_paintable_hex("#08201F"));
        assert!(is_paintable_hex("#08201f"));
        for junk in ["", "teal", "#fff", "#12345", "#1234567", "123456"] {
            assert!(!is_paintable_hex(junk), "{junk:?}");
        }
    }

    #[test]
    fn truecolor_policy_respects_explicit_force_no_color_and_apple_downgrade() {
        assert!(!should_force_truecolor(env_from(&[])));
        assert!(should_force_truecolor(env_from(&[(
            "HERMES_TUI_TRUECOLOR",
            "1"
        )])));
        assert!(!should_force_truecolor(env_from(&[(
            "HERMES_TUI_TRUECOLOR",
            "0"
        )])));
        assert!(!should_force_truecolor(env_from(&[
            ("HERMES_TUI_TRUECOLOR", "1"),
            ("NO_COLOR", "1")
        ])));
        assert!(!should_force_truecolor(env_from(&[(
            "TERM_PROGRAM",
            "Apple_Terminal"
        )])));

        let apple_true = env_from(&[
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("COLORTERM", "truecolor"),
            ("FORCE_COLOR", "3"),
        ]);
        assert!(should_downgrade_apple_terminal_truecolor(&apple_true));
        let plan = plan_truecolor_env(&apple_true);
        assert!(plan.remove_colorterm);
        assert!(plan.remove_force_color);
        assert!(!plan.set_force_color_3);

        let vscode_true = env_from(&[
            ("TERM_PROGRAM", "vscode"),
            ("COLORTERM", "truecolor"),
            ("FORCE_COLOR", "3"),
        ]);
        assert!(!should_downgrade_apple_terminal_truecolor(&vscode_true));
        assert_eq!(
            plan_truecolor_env(&vscode_true),
            TruecolorEnvPlan::default()
        );

        let forced = plan_truecolor_env(env_from(&[("HERMES_TUI_TRUECOLOR", "1")]));
        assert!(forced.set_colorterm_truecolor);
        assert!(forced.set_force_color_3);
        assert!(!forced.remove_colorterm);

        let forced_existing = plan_truecolor_env(env_from(&[
            ("FORCE_COLOR", "0"),
            ("COLORTERM", "truecolor"),
            ("HERMES_TUI_TRUECOLOR", "1"),
        ]));
        assert!(!forced_existing.set_colorterm_truecolor);
        assert!(forced_existing.set_force_color_3);
    }

    #[test]
    fn osc_color_parser_matches_upstream_rgb_scaling_and_hex_forms() {
        assert_eq!(
            parse_osc_color("rgb:1e1e/2a2a/3f3f").as_deref(),
            Some("#1e2a3f")
        );
        assert_eq!(
            parse_osc_color("rgb:ffff/ffff/ffff").as_deref(),
            Some("#ffffff")
        );
        assert_eq!(
            parse_osc_color("rgb:0000/0000/0000").as_deref(),
            Some("#000000")
        );
        assert_eq!(parse_osc_color("rgb:f/f/f").as_deref(), Some("#ffffff"));
        assert_eq!(parse_osc_color("rgb:ff/ff/ff").as_deref(), Some("#ffffff"));
        assert_eq!(
            parse_osc_color("rgb:fff/fff/fff").as_deref(),
            Some("#ffffff")
        );
        assert_eq!(parse_osc_color("rgb:8/0/0").as_deref(), Some("#880000"));
        assert_eq!(
            parse_osc_color("rgba:1e1e/2a2a/3f3f/ffff").as_deref(),
            Some("#1e2a3f")
        );
        assert_eq!(parse_osc_color("#1e2a3f").as_deref(), Some("#1e2a3f"));
        assert_eq!(parse_osc_color("1e2a3f").as_deref(), Some("#1e2a3f"));
        assert_eq!(parse_osc_color("#abc").as_deref(), Some("#aabbcc"));
        assert_eq!(parse_osc_color("#1e1e2a2a3f3f").as_deref(), Some("#1e2a3f"));
        for junk in ["", "rgb:zz/zz/zz", "rgb:1e1e/2a2a", "notacolor"] {
            assert_eq!(parse_osc_color(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn osc_color_probe_streams_replies_handles_bel_st_and_times_out() {
        assert_eq!(osc_color_query(11), "\x1b]11;?\x07");
        assert_eq!(osc_color_queries(), "\x1b]10;?\x07\x1b]11;?\x07");
        let wrapped = osc_color_queries_wrapped(true, false);
        assert!(wrapped.starts_with("\x1bPtmux;"), "{wrapped:?}");

        let mut probe = OscColorProbe::new(1_000, 150);
        assert_eq!(probe.deadline_ms(), 1_150);
        assert!(!probe.expired(1_149));
        assert!(probe.expired(1_150));
        // Reply split across reads, ST terminator, interleaved keystrokes ignored.
        assert!(probe.feed(b"keystroke\x1b]11;rgb:1e1e/").is_empty());
        let replies = probe.feed(b"1e1e/2e2e\x1b\\more\x1b]10;rgb:cccc/cccc/cccc\x07");
        assert_eq!(
            replies,
            vec![(11, "#1e1e2e".to_owned()), (10, "#cccccc".to_owned())]
        );
        assert!(probe.is_complete());
        assert_eq!(probe.background(), Some("#1e1e2e"));
        assert_eq!(probe.foreground(), Some("#cccccc"));
        // First writer wins on a re-probe; unrelated OSC payloads are ignored.
        assert!(
            probe
                .feed(b"\x1b]11;rgb:ffff/ffff/ffff\x07\x1b]2;title\x07")
                .is_empty()
        );
        assert_eq!(probe.background(), Some("#1e1e2e"));
        let mut partial = OscColorProbe::new(0, 100);
        assert!(partial.feed(b"\x1b]10;rgb:1234").is_empty());
        assert_eq!(partial.foreground(), None);
        assert!(!partial.is_complete());
    }

    #[test]
    fn foreground_polarity_tiebreak_matches_upstream() {
        assert_eq!(
            polarity_background_from_foreground("#cccccc"),
            Some("#1e1e1e")
        );
        assert_eq!(
            polarity_background_from_foreground("#333333"),
            Some("#ffffff")
        );
        assert_eq!(polarity_background_from_foreground("#000000"), None);
        assert_eq!(polarity_background_from_foreground("#ffffff"), None);
        assert_eq!(polarity_background_from_foreground("#808080"), None);
        assert_eq!(polarity_background_from_foreground("not-a-color"), None);
        assert!(relative_luminance_hex("#ffffff").unwrap() > 0.99);
    }
}
