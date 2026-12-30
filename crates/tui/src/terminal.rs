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
}
