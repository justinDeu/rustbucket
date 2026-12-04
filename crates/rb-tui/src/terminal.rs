//! Terminal modes the TUI switches on, and the one teardown that switches
//! them off again.
//!
//! Raw mode and the alternate screen belong to ratatui. On top of those the
//! TUI asks the terminal for bracketed paste, mouse reporting and extended
//! key reporting. Each of them outlives the process unless it is switched
//! off on the way out: a shell left with mouse reporting on prints an escape
//! sequence for every mouse movement.
//!
//! [`Modes`] remembers what was switched on so [`restore`] undoes exactly
//! that, on every exit path: normal return, error, signal, startup failure,
//! panic. The process-wide instance lives in a static because the terminal is
//! process-wide and a panic hook cannot borrow runtime state.

use crossterm::Command;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use std::io::Write;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

pub(crate) fn keyboard_enhancement_flags_for_input() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
}

/// The shape the terminal cursor takes. `rb.opt.ui.input.cursor` names one
/// by word for each mode, like `guicursor`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    #[default]
    Bar,
    Underline,
}

impl CursorShape {
    /// The shape a word names, or `None` when the word is not one.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "block" => Some(Self::Block),
            "bar" => Some(Self::Bar),
            "underline" => Some(Self::Underline),
            _ => None,
        }
    }

    /// The name the shape goes by in Lua.
    pub fn name(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Bar => "bar",
            Self::Underline => "underline",
        }
    }
}

/// A cursor shape plus whether it blinks: what a frame asks the terminal
/// for. Sent only when it changes ([`Modes::set_cursor_style`] memoizes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorStyle {
    pub shape: CursorShape,
    pub blink: bool,
}

impl CursorStyle {
    fn command(self) -> SetCursorStyle {
        match (self.shape, self.blink) {
            (CursorShape::Block, true) => SetCursorStyle::BlinkingBlock,
            (CursorShape::Block, false) => SetCursorStyle::SteadyBlock,
            (CursorShape::Bar, true) => SetCursorStyle::BlinkingBar,
            (CursorShape::Bar, false) => SetCursorStyle::SteadyBar,
            (CursorShape::Underline, true) => SetCursorStyle::BlinkingUnderScore,
            (CursorShape::Underline, false) => SetCursorStyle::SteadyUnderScore,
        }
    }

    /// The number that stands for the style in `Modes::cursor_style`: the
    /// DECSCUSR number of the shape's blinking (odd) and steady (even) form,
    /// 0 the terminal's own default.
    fn code(self) -> u8 {
        match (self.shape, self.blink) {
            (CursorShape::Block, true) => 1,
            (CursorShape::Block, false) => 2,
            (CursorShape::Bar, true) => 3,
            (CursorShape::Bar, false) => 4,
            (CursorShape::Underline, true) => 5,
            (CursorShape::Underline, false) => 6,
        }
    }
}

pub(crate) struct EnableXtermModifyOtherKeys;

impl Command for EnableXtermModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1B[>4;1m")
    }
}

pub(crate) struct DisableXtermModifyOtherKeys;

impl Command for DisableXtermModifyOtherKeys {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1B[>4m")
    }
}

/// Write one command and flush it. A terminal that is gone cannot be told
/// anything, so the caller only learns whether the bytes went out.
fn send(out: &mut impl Write, command: impl Command) -> bool {
    crossterm::execute!(out, command).is_ok()
}

/// Which optional terminal modes are currently on.
struct Modes {
    bracketed_paste: AtomicBool,
    mouse_capture: AtomicBool,
    keyboard_enhancements: AtomicBool,
    focus_change: AtomicBool,
    /// The cursor shape in force, as [`CursorStyle::code`] tells it: 0 is the
    /// terminal's own default.
    cursor_style: AtomicU8,
}

impl Modes {
    const fn new() -> Self {
        Self {
            bracketed_paste: AtomicBool::new(false),
            mouse_capture: AtomicBool::new(false),
            keyboard_enhancements: AtomicBool::new(false),
            focus_change: AtomicBool::new(false),
            cursor_style: AtomicU8::new(0),
        }
    }

    /// Ask the terminal to report when its window gains or loses focus, so
    /// `rb.ui.on("focus")` has something to hear.
    fn enable_focus_change(&self, out: &mut impl Write) {
        if send(out, EnableFocusChange) {
            self.focus_change.store(true, Ordering::SeqCst);
        }
    }

    /// Ask the terminal to wrap pasted text in markers, so a paste arrives as
    /// one event instead of as key presses whose newlines read as Enter.
    fn enable_bracketed_paste(&self, out: &mut impl Write) {
        if send(out, EnableBracketedPaste) {
            self.bracketed_paste.store(true, Ordering::SeqCst);
        }
    }

    fn enable_keyboard_enhancements(&self, out: &mut impl Write) {
        if send(out, EnableXtermModifyOtherKeys)
            && send(
                out,
                PushKeyboardEnhancementFlags(keyboard_enhancement_flags_for_input()),
            )
        {
            self.keyboard_enhancements.store(true, Ordering::SeqCst);
        }
    }

    /// Switch mouse reporting to `on`. Returns the state it is in afterwards.
    fn set_mouse_capture(&self, out: &mut impl Write, on: bool) -> bool {
        let was = self.mouse_capture.load(Ordering::SeqCst);
        if was == on {
            return was;
        }
        let sent = if on {
            send(out, EnableMouseCapture)
        } else {
            send(out, DisableMouseCapture)
        };
        if sent {
            self.mouse_capture.store(on, Ordering::SeqCst);
            on
        } else {
            was
        }
    }

    /// Give the cursor a shape, or hand it back to the terminal's default.
    /// Writes nothing when the shape is the one in force. Unlike the modes
    /// above this is a setting of the user's terminal, so [`restore`] puts
    /// the default back on the way out.
    fn set_cursor_style(&self, out: &mut impl Write, style: Option<CursorStyle>) {
        let code = style.map_or(0, CursorStyle::code);
        if self.cursor_style.swap(code, Ordering::SeqCst) == code {
            return;
        }
        let command = match style {
            Some(shape) => shape.command(),
            None => SetCursorStyle::DefaultUserShape,
        };
        // The swap already made the change ours; a write that fails leaves
        // the flag wrong, but a terminal that is gone cannot be told.
        send(out, command);
    }

    /// Switch the modes off for a child process that takes the terminal over,
    /// remembering what was on.
    fn suspend(&self, out: &mut impl Write) -> Suspended {
        let suspended = Suspended {
            mouse_capture: self.mouse_capture.load(Ordering::SeqCst),
        };
        self.leave(out);
        suspended
    }

    /// Switch back on what [`Modes::suspend`] switched off. Bracketed paste
    /// and the key reporting always come back, mouse reporting only if it was
    /// on: a child that ends without a trace of them must not leave the TUI
    /// pasting one key at a time.
    fn resume(&self, out: &mut impl Write, suspended: &Suspended) {
        self.enable_bracketed_paste(out);
        self.set_mouse_capture(out, suspended.mouse_capture);
        self.enable_keyboard_enhancements(out);
        self.enable_focus_change(out);
    }

    /// Switch off whatever is on. Each flag is cleared before its sequence is
    /// written, so a second call writes nothing.
    fn leave(&self, out: &mut impl Write) {
        self.set_cursor_style(out, None);
        if self.keyboard_enhancements.swap(false, Ordering::SeqCst) {
            send(out, DisableXtermModifyOtherKeys);
            send(out, PopKeyboardEnhancementFlags);
        }
        if self.mouse_capture.swap(false, Ordering::SeqCst) {
            send(out, DisableMouseCapture);
        }
        if self.focus_change.swap(false, Ordering::SeqCst) {
            send(out, DisableFocusChange);
        }
        if self.bracketed_paste.swap(false, Ordering::SeqCst) {
            send(out, DisableBracketedPaste);
        }
    }
}

/// What [`suspend`] took away, for [`resume`] to give back.
pub(crate) struct Suspended {
    mouse_capture: bool,
}

static MODES: Modes = Modes::new();

/// Take over the terminal: raw mode and the alternate screen, then bracketed
/// paste, extended key reporting and, when `mouse_capture` is set, mouse
/// reporting.
pub(crate) fn enter(mouse_capture: bool) -> ratatui::DefaultTerminal {
    let terminal = ratatui::init();
    // After `ratatui::init`, so this hook runs before the one ratatui just
    // installed: the modes go off while the alternate screen is still up.
    // The kitty keyboard flags are kept per screen, and popping them after
    // leaving would pop the shell's.
    install_panic_hook();
    let mut out = std::io::stdout();
    MODES.enable_bracketed_paste(&mut out);
    MODES.set_mouse_capture(&mut out, mouse_capture);
    MODES.enable_keyboard_enhancements(&mut out);
    MODES.enable_focus_change(&mut out);
    terminal
}

/// Give the terminal to a child process, such as `$EDITOR`: switch the modes
/// off, leave the alternate screen and raw mode. Errors are ignored, since a
/// terminal that cannot be changed cannot be told anything. [`resume`] undoes
/// it.
pub(crate) fn suspend() -> Suspended {
    let mut out = std::io::stdout();
    let suspended = MODES.suspend(&mut out);
    let _ = crossterm::execute!(
        out,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = crossterm::terminal::disable_raw_mode();
    suspended
}

/// Take the terminal back after [`suspend`]: raw mode and the alternate
/// screen, then bracketed paste, key reporting and, if it was on, mouse
/// reporting. The caller redraws the whole screen.
pub(crate) fn resume(suspended: Suspended) {
    let mut out = std::io::stdout();
    let _ = crossterm::terminal::enable_raw_mode();
    let _ = crossterm::execute!(out, crossterm::terminal::EnterAlternateScreen);
    MODES.resume(&mut out, &suspended);
}

/// Switch mouse reporting on or off while the TUI runs. Returns the state it
/// is in afterwards.
pub(crate) fn set_mouse_capture(on: bool) -> bool {
    MODES.set_mouse_capture(&mut std::io::stdout(), on)
}

/// Give the terminal cursor the shape the frame's cursor asked for
/// (`rb.opt.ui.input.cursor`). Called after each frame, like
/// [`set_mouse_capture`]: the no-op of an unchanged shape costs nothing.
pub(crate) fn set_cursor_style(style: Option<CursorStyle>) {
    MODES.set_cursor_style(&mut std::io::stdout(), style)
}

/// Hand the terminal back: switch off every mode [`enter`] or a later toggle
/// switched on, then leave the alternate screen and raw mode. Safe on any
/// path and any number of times, including before [`enter`].
pub fn restore() {
    MODES.leave(&mut std::io::stdout());
    ratatui::restore();
}

/// The bytes that raise a terminal notification, or `None` for a method that
/// raises none. `method` is `osc9`, `osc777` or `bell`. The text is cut to
/// one line without the characters that end or split the sequence. Inside
/// tmux an OSC sequence goes through its pass-through wrapper.
pub(crate) fn notification_bytes(
    method: &str,
    title: &str,
    body: &str,
    in_tmux: bool,
) -> Option<Vec<u8>> {
    fn clean(text: &str, separator_safe: bool) -> String {
        text.chars()
            .take(200)
            .map(|c| match c {
                c if c.is_control() => ' ',
                ';' if separator_safe => ',',
                c => c,
            })
            .collect()
    }
    let sequence = match method {
        "bell" => return Some(b"\x07".to_vec()),
        "osc9" => format!("\x1b]9;{}\x07", clean(body, false)),
        "osc777" => format!(
            "\x1b]777;notify;{};{}\x07",
            clean(title, true),
            clean(body, true)
        ),
        _ => return None,
    };
    Some(if in_tmux {
        // tmux forwards a DCS sequence and wants each ESC inside it doubled.
        format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b")).into_bytes()
    } else {
        sequence.into_bytes()
    })
}

fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            tracing::error!(panic = %info, "tui panicked");
            eprintln!("\n--- panic ---");
            eprintln!("{info}");
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(f: impl FnOnce(&mut Vec<u8>)) -> String {
        let mut out = Vec::new();
        f(&mut out);
        String::from_utf8(out).expect("escape sequences are ascii")
    }

    const PASTE_ON: &str = "\x1b[?2004h";
    const PASTE_OFF: &str = "\x1b[?2004l";
    const MOUSE_ON: &str = "\x1b[?1000h";
    const MOUSE_OFF: &str = "\x1b[?1000l";

    #[test]
    fn a_child_process_gets_the_modes_off_and_the_tui_gets_them_back() {
        let modes = Modes::new();
        written(|out| {
            modes.enable_bracketed_paste(out);
            modes.set_mouse_capture(out, true);
        });

        let mut suspended = None;
        let off = written(|out| suspended = Some(modes.suspend(out)));
        assert!(off.contains(PASTE_OFF), "{off:?}");
        assert!(off.contains(MOUSE_OFF), "{off:?}");

        let on = written(|out| modes.resume(out, &suspended.unwrap()));
        assert!(on.contains(PASTE_ON), "paste is back on: {on:?}");
        assert!(on.contains(MOUSE_ON), "mouse was on, so it is back: {on:?}");
    }

    #[test]
    fn mouse_reporting_that_was_off_stays_off_after_a_child_process() {
        let modes = Modes::new();
        written(|out| modes.enable_bracketed_paste(out));
        let mut suspended = None;
        written(|out| suspended = Some(modes.suspend(out)));
        let on = written(|out| modes.resume(out, &suspended.unwrap()));
        assert!(on.contains(PASTE_ON));
        assert!(!on.contains(MOUSE_ON), "{on:?}");
    }

    #[test]
    fn keyboard_enhancement_flags_stay_minimal() {
        // Hold-to-talk uses the auto-repeat Press stream (not kitty release
        // events, which tmux doesn't proxy), so we must NOT request the
        // global escape-code reporting flags.
        let flags = keyboard_enhancement_flags_for_input();
        assert!(
            flags.contains(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
            "Shift+Enter is indistinguishable from Enter unless CSI-u disambiguation is enabled"
        );
        assert!(!flags.contains(KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES));
    }

    #[test]
    fn tmux_keyboard_enhancement_requests_xterm_extended_mode() {
        let mut enable = String::new();
        EnableXtermModifyOtherKeys.write_ansi(&mut enable).unwrap();
        assert_eq!(enable, "\x1B[>4;1m");

        let mut disable = String::new();
        DisableXtermModifyOtherKeys
            .write_ansi(&mut disable)
            .unwrap();
        assert_eq!(disable, "\x1B[>4m");
    }

    #[test]
    fn bracketed_paste_is_enabled_then_disabled_on_leave() {
        let modes = Modes::new();
        let on = written(|out| modes.enable_bracketed_paste(out));
        assert_eq!(on, PASTE_ON);

        let off = written(|out| modes.leave(out));
        assert_eq!(off, PASTE_OFF);
    }

    #[test]
    fn leave_undoes_every_mode_that_was_enabled() {
        let modes = Modes::new();
        written(|out| {
            modes.enable_bracketed_paste(out);
            modes.set_mouse_capture(out, true);
            modes.enable_keyboard_enhancements(out);
        });

        let off = written(|out| modes.leave(out));
        assert!(off.contains(PASTE_OFF), "paste left on: {off:?}");
        assert!(off.contains(MOUSE_OFF), "mouse left on: {off:?}");
        assert!(off.contains("\x1b[>4m"), "modifyOtherKeys left on: {off:?}");
        assert!(off.contains("\x1b[<1u"), "key flags not popped: {off:?}");
    }

    #[test]
    fn focus_reporting_is_asked_for_and_given_back() {
        let modes = Modes::new();
        let on = written(|out| modes.enable_focus_change(out));
        assert_eq!(on, "\x1b[?1004h");
        assert_eq!(written(|out| modes.leave(out)), "\x1b[?1004l");
        assert_eq!(written(|out| modes.leave(out)), "");
    }

    #[test]
    fn a_child_process_gets_focus_reporting_off_and_the_tui_gets_it_back() {
        let modes = Modes::new();
        written(|out| modes.enable_focus_change(out));
        let mut suspended = None;
        let off = written(|out| suspended = Some(modes.suspend(out)));
        assert!(off.contains("\x1b[?1004l"), "{off:?}");
        let on = written(|out| modes.resume(out, &suspended.unwrap()));
        assert!(on.contains("\x1b[?1004h"), "{on:?}");
    }

    #[test]
    fn notifications_go_out_by_the_method_asked_for() {
        let bytes = |method, in_tmux| {
            notification_bytes(method, "rustbucket", "done; all green", in_tmux)
                .map(|b| String::from_utf8(b).unwrap())
        };
        assert_eq!(bytes("bell", false).as_deref(), Some("\x07"));
        assert_eq!(
            bytes("osc9", false).as_deref(),
            Some("\x1b]9;done; all green\x07")
        );
        // A semicolon would split the fields of OSC 777.
        assert_eq!(
            bytes("osc777", false).as_deref(),
            Some("\x1b]777;notify;rustbucket;done, all green\x07")
        );
        assert_eq!(bytes("off", false), None);
        assert_eq!(bytes("nonsense", false), None);
    }

    #[test]
    fn a_notification_in_tmux_goes_through_the_wrapper() {
        let wrapped =
            String::from_utf8(notification_bytes("osc9", "rustbucket", "hi", true).unwrap())
                .unwrap();
        assert_eq!(wrapped, "\x1bPtmux;\x1b\x1b]9;hi\x07\x1b\\");
    }

    #[test]
    fn notification_text_cannot_end_the_sequence_early() {
        let bytes =
            notification_bytes("osc9", "rustbucket", "a\x07b\x1b]52;c;x\x07", false).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        // Only the sequence's own terminator is left.
        assert_eq!(text.matches('\x07').count(), 1, "{text:?}");
        assert_eq!(text.matches('\x1b').count(), 1, "{text:?}");
    }

    #[test]
    fn leave_writes_nothing_for_modes_never_enabled() {
        let modes = Modes::new();
        assert_eq!(written(|out| modes.leave(out)), "");

        // Only what was switched on is switched off.
        written(|out| modes.enable_bracketed_paste(out));
        assert_eq!(written(|out| modes.leave(out)), PASTE_OFF);
    }

    #[test]
    fn leave_is_idempotent() {
        // The panic hook, the error path and the normal exit can all run
        // `restore` in one process; the second run must not write again.
        let modes = Modes::new();
        written(|out| {
            modes.enable_bracketed_paste(out);
            modes.set_mouse_capture(out, true);
        });
        assert_ne!(written(|out| modes.leave(out)), "");
        assert_eq!(written(|out| modes.leave(out)), "");
    }

    #[test]
    fn mouse_capture_toggles_and_skips_redundant_writes() {
        let modes = Modes::new();

        let on = written(|out| assert!(modes.set_mouse_capture(out, true)));
        assert!(on.contains(MOUSE_ON), "unexpected enable: {on:?}");
        assert_eq!(
            written(|out| assert!(modes.set_mouse_capture(out, true))),
            "",
            "already on: nothing to write"
        );

        let off = written(|out| assert!(!modes.set_mouse_capture(out, false)));
        assert!(off.contains(MOUSE_OFF), "unexpected disable: {off:?}");
        assert_eq!(
            written(|out| assert!(!modes.set_mouse_capture(out, false))),
            "",
            "already off: nothing to write"
        );
    }

    #[test]
    fn mouse_capture_switched_off_at_runtime_is_not_disabled_again_on_leave() {
        let modes = Modes::new();
        written(|out| {
            modes.set_mouse_capture(out, true);
            modes.set_mouse_capture(out, false);
        });
        assert_eq!(written(|out| modes.leave(out)), "");
    }

    /// A writer that fails, standing in for a terminal that went away.
    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_mode_that_could_not_be_enabled_is_not_recorded() {
        let modes = Modes::new();
        modes.enable_bracketed_paste(&mut Closed);
        assert!(!modes.set_mouse_capture(&mut Closed, true));
        modes.enable_keyboard_enhancements(&mut Closed);
        assert_eq!(written(|out| modes.leave(out)), "");
    }
}
