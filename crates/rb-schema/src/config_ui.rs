//! Declarative UI data. Executable prompt functions belong in UI callbacks,
//! not in the side-effect-free option collector.
use crate::knob::Knob;
use serde::{Deserialize, Serialize};

macro_rules! object {
    ($name:ident { $($field:ident : $ty:ty),* $(,)? }) => {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub struct $name { $(pub $field: $ty),* }
    };
}
/// Pace of a redraw when the frame before queued another, in ms.
pub const REDRAW_PACE_MS: Knob = Knob::new(33, 8, 1_000);
/// Cursor blink half-period in ms. 0 turns the blink off.
pub const CURSOR_BLINK_MS: Knob = Knob::new(500, 100, 5_000);
/// How long the keyboard rests before an approval or question card takes a
/// key, in ms. It can only be lengthened: a gap shorter than ordinary typing
/// would let a key typed for the input answer a card that comes up under it.
pub const APPROVAL_QUIET_MS: Knob = Knob::new(400, 400, 5_000);
/// Window for the second Ctrl+C that exits, in ms.
pub const CANCEL_DOUBLE_PRESS_MS: Knob = Knob::new(2_000, 500, 10_000);

/// How long a started key chord waits for its next key before the key hints
/// list the possible ones, in ms.
pub const KEY_HINTS_DELAY_MS: Knob = Knob::new(400, 100, 5_000);

/// `rb.opt.ui.key_hints`. The popup that lists what can follow a chord's
/// first keys, once `delay_ms` passes with no key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyHintsOptions {
    pub enabled: bool,
    pub delay_ms: u32,
}

impl Default for KeyHintsOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            delay_ms: KEY_HINTS_DELAY_MS.default_u32(),
        }
    }
}

impl KeyHintsOptions {
    pub fn validate(&self) -> Result<(), String> {
        KEY_HINTS_DELAY_MS.check("ui.key_hints.delay_ms", self.delay_ms.into())
    }
}

/// A border of `rb.opt.ui.kit`: a shape by name, or eight characters in
/// Neovim's order (top-left, top, top-right, right, bottom-right, bottom,
/// bottom-left, left).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KitBorder {
    Named(String),
    Chars(Vec<String>),
}

/// Padding of `rb.opt.ui.kit`: `n`, `{ v, h }` or `{ top, right, bottom, left }`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KitPadding {
    All(u8),
    Sides(Vec<u8>),
}

/// The backdrop of `rb.opt.ui.kit`: `false`, a dim percent or a theme style.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KitBackdrop {
    Off(bool),
    Dim(u8),
    Style(String),
}

/// `rb.opt.ui.kit`: how kit windows look unless a window or its preset says
/// otherwise. The kit reads it when a window mounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KitOptions {
    pub border: KitBorder,
    pub title_pos: String,
    pub footer_pos: String,
    pub padding: KitPadding,
    /// `None` leaves it to the window's preset.
    #[serde(default)]
    pub backdrop: Option<KitBackdrop>,
}

impl Default for KitOptions {
    fn default() -> Self {
        Self {
            border: KitBorder::Named("rounded".into()),
            title_pos: "left".into(),
            footer_pos: "right".into(),
            padding: KitPadding::Sides(vec![0, 1]),
            backdrop: None,
        }
    }
}

const KIT_BORDERS: &[&str] = &["none", "plain", "rounded", "double", "thick", "horizontal"];
const KIT_POSITIONS: &[&str] = &["left", "center", "right"];

impl KitOptions {
    pub fn validate(&self) -> Result<(), String> {
        match &self.border {
            KitBorder::Named(name) if !KIT_BORDERS.contains(&name.as_str()) => {
                return Err(format!(
                    "ui.kit.border is {name:?}, not one of {}, or eight characters",
                    KIT_BORDERS.join(", ")
                ));
            }
            KitBorder::Chars(chars) if chars.len() != 8 => {
                return Err(format!(
                    "ui.kit.border has {} characters, not 8 (Neovim's order)",
                    chars.len()
                ));
            }
            _ => {}
        }
        for (key, value) in [
            ("title_pos", &self.title_pos),
            ("footer_pos", &self.footer_pos),
        ] {
            if !KIT_POSITIONS.contains(&value.as_str()) {
                return Err(format!(
                    "ui.kit.{key} is {value:?}, not left, center or right"
                ));
            }
        }
        let sides: &[u8] = match &self.padding {
            KitPadding::All(n) => std::slice::from_ref(n),
            KitPadding::Sides(sides) => sides,
        };
        if !matches!(sides.len(), 1 | 2 | 4) || sides.iter().any(|n| *n > 8) {
            return Err(
                "ui.kit.padding takes n, { v, h } or { top, right, bottom, left }, each 0 to 8"
                    .into(),
            );
        }
        match &self.backdrop {
            Some(KitBackdrop::Off(true)) => {
                Err("ui.kit.backdrop is false, a dim percent 1 to 100 or a style name".into())
            }
            Some(KitBackdrop::Dim(n)) if !(1..=100).contains(n) => {
                Err(format!("ui.kit.backdrop is {n}, outside 1..=100"))
            }
            _ => Ok(()),
        }
    }
}

/// Soft budget of one `row`-class surface hook call, in ms. A hook over it
/// three times in 10 s draws one warning per session; nothing is disabled.
pub const HOOK_BUDGET_ROW_MS: Knob = Knob::new(1, 0, 1_000);
/// Soft budget of one `card`-class surface hook call, in ms.
pub const HOOK_BUDGET_CARD_MS: Knob = Knob::new(8, 0, 10_000);

// `rb.opt.ui.hooks`: the soft budgets of the surface hook wrapper
// (`runtime/doc/surfaces.md`). They are targets, not ceilings: the
// wall-clock ceiling that stops a runaway hook lives in the UI host, and
// slowness never disables a hook. (`object!` is a macro invocation, so a
// doc comment here would be unused.)
object!(HooksOptions {
    budget_row_ms: u32,
    budget_card_ms: u32,
});

impl Default for HooksOptions {
    fn default() -> Self {
        Self {
            budget_row_ms: HOOK_BUDGET_ROW_MS.default_u32(),
            budget_card_ms: HOOK_BUDGET_CARD_MS.default_u32(),
        }
    }
}

impl HooksOptions {
    pub fn validate(&self) -> Result<(), String> {
        HOOK_BUDGET_ROW_MS.check("ui.hooks.budget_row_ms", self.budget_row_ms.into())?;
        HOOK_BUDGET_CARD_MS.check("ui.hooks.budget_card_ms", self.budget_card_ms.into())
    }
}

/// `rb.opt.ui.timing`. Read once when the UI config loads and kept in the
/// runtime as plain numbers: nothing here is a Lua call per frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiTimingOptions {
    pub redraw_pace_ms: u32,
    pub cursor_blink_ms: u32,
    pub approval_quiet_ms: u32,
    pub cancel_double_press_ms: u32,
}

impl Default for UiTimingOptions {
    fn default() -> Self {
        Self {
            redraw_pace_ms: REDRAW_PACE_MS.default_u32(),
            cursor_blink_ms: CURSOR_BLINK_MS.default_u32(),
            approval_quiet_ms: APPROVAL_QUIET_MS.default_u32(),
            cancel_double_press_ms: CANCEL_DOUBLE_PRESS_MS.default_u32(),
        }
    }
}

impl UiTimingOptions {
    pub fn validate(&self) -> Result<(), String> {
        REDRAW_PACE_MS.check("ui.timing.redraw_pace_ms", self.redraw_pace_ms.into())?;
        // Zero is the blink's off switch; any other value is a real period.
        if self.cursor_blink_ms != 0 {
            CURSOR_BLINK_MS.check(
                "ui.timing.cursor_blink_ms (0 turns the blink off)",
                self.cursor_blink_ms.into(),
            )?;
        }
        APPROVAL_QUIET_MS.check("ui.timing.approval_quiet_ms", self.approval_quiet_ms.into())?;
        CANCEL_DOUBLE_PRESS_MS.check(
            "ui.timing.cancel_double_press_ms",
            self.cancel_double_press_ms.into(),
        )
    }
}

object!(DictationOptions {
    enabled: bool, mode: String, hold_key: String, tap_threshold_ms: u64,
    hold_requires_empty_input: bool, hotkey: Option<String>,
    stt: SttOptions, capture: CaptureOptions, refine: RefineOptions
});
object!(SttOptions {
    engine: String, whisper_cpp: WhisperOptions, command: Option<Vec<String>>,
    api: Option<ApiSttOptions>
});
object!(WhisperOptions {
    binary: Option<String>, model: Option<String>, language: String,
    prompt: Option<String>, prompt_file: Option<String>
});
object!(ApiSttOptions { base_url: Option<String>, api_key_env: Option<String>, model: Option<String> });
object!(CaptureOptions {
    backend: String,
    device: String,
    sample_rate: u32,
    max_seconds: u64,
    mute_threshold_db: f32
});
object!(RefineOptions {
    enabled: bool, engine: String, provider: Option<String>, model: Option<String>,
    temperature: Option<f32>, prompt: Option<String>, prompt_file: Option<String>,
    command: Option<Vec<String>>
});

impl Default for DictationOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "hold".into(),
            hold_key: "space".into(),
            tap_threshold_ms: 200,
            hold_requires_empty_input: true,
            hotkey: None,
            stt: SttOptions {
                engine: "whisper-cpp".into(),
                command: None,
                api: None,
                whisper_cpp: WhisperOptions {
                    binary: None,
                    model: None,
                    language: "auto".into(),
                    prompt: None,
                    prompt_file: None,
                },
            },
            capture: CaptureOptions {
                backend: "ffmpeg".into(),
                device: "default".into(),
                sample_rate: 16_000,
                max_seconds: 600,
                mute_threshold_db: -80.0,
            },
            refine: RefineOptions {
                enabled: true,
                engine: "provider".into(),
                provider: Some("zai-coding".into()),
                model: Some("glm-4.6".into()),
                temperature: Some(0.1),
                prompt: None,
                prompt_file: None,
                command: None,
            },
        }
    }
}

impl DictationOptions {
    pub fn validate(&self) -> Result<(), String> {
        if !["hold", "toggle"].contains(&self.mode.as_str()) {
            return Err("ui.dictation.mode must be hold or toggle".into());
        }
        if self.hold_key.trim().is_empty() || self.tap_threshold_ms == 0 {
            return Err("dictation hold key and tap threshold must be nonempty/positive".into());
        }
        if ![
            "whisper-cpp",
            "openai-whisper",
            "command",
            "openai-api",
            "zai-api",
        ]
        .contains(&self.stt.engine.as_str())
        {
            return Err("unknown dictation STT engine".into());
        }
        if !["provider", "command", "none"].contains(&self.refine.engine.as_str()) {
            return Err("unknown dictation refine engine".into());
        }
        if !["ffmpeg", "cpal"].contains(&self.capture.backend.as_str()) {
            return Err("unknown dictation capture backend".into());
        }
        if self.capture.sample_rate == 0
            || self.capture.max_seconds == 0
            || !self.capture.mute_threshold_db.is_finite()
        {
            return Err("invalid dictation capture limits".into());
        }
        if self
            .refine
            .temperature
            .is_some_and(|v| !v.is_finite() || v < 0.0)
        {
            return Err("dictation temperature must be finite and nonnegative".into());
        }
        for command in [&self.stt.command, &self.refine.command]
            .into_iter()
            .flatten()
        {
            if command.is_empty() || command[0].trim().is_empty() {
                return Err("dictation command must name an executable".into());
            }
        }
        Ok(())
    }
}

/// How many messages `rb.ui.msg` keeps in its history ring. 0 keeps none.
pub const MESSAGES_HISTORY: Knob = Knob::new(500, 0, 10_000);
/// The levels of a message, quietest first.
pub const MESSAGE_LEVELS: &[&str] = &["debug", "info", "warn", "error"];
/// The longest a route may hold a message up, in ms (`rb.ui.notify`'s own
/// ceiling).
pub const MESSAGE_TIMEOUT_MS: u64 = 600_000;

/// A string or a list of them: the `kind`, `level` and `source` fields of a
/// message filter take either.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn each(&self, field: &str) -> Result<(), String> {
        let items: &[String] = match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(list) => list,
        };
        if items.is_empty() || items.iter().any(|item| item.trim().is_empty()) {
            return Err(format!("{field} must be a name or a list of names"));
        }
        Ok(())
    }

    fn among(&self, field: &str, range: &[&str]) -> Result<(), String> {
        self.each(field)?;
        let items: &[String] = match self {
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(list) => list,
        };
        if let Some(found) = items.iter().find(|item| !range.contains(&item.as_str())) {
            return Err(format!(
                "{field} is {found:?}, not one of {}",
                range.join(", ")
            ));
        }
        Ok(())
    }
}

/// The filter of a message route, in the manner of noice.nvim: every field
/// must hold. `find` is a Lua pattern. A function filter is Lua's to check:
/// config files are data.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<OneOrMany>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<OneOrMany>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub find: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any: Option<Vec<MessageFilter>>,
    #[serde(rename = "not", default, skip_serializing_if = "Option::is_none")]
    pub not: Option<Box<MessageFilter>>,
}

impl MessageFilter {
    /// The fields are names and numbers, and a level is one of the four.
    pub fn check(&self, field: &str) -> Result<(), String> {
        if let Some(kind) = &self.kind {
            kind.each(&format!("{field}.kind"))?;
        }
        if let Some(level) = &self.level {
            level.among(&format!("{field}.level"), MESSAGE_LEVELS)?;
        }
        if let Some(found) = &self.min_level
            && !MESSAGE_LEVELS.contains(&found.as_str())
        {
            return Err(format!(
                "{field}.min_level is {found:?}, not one of {}",
                MESSAGE_LEVELS.join(", ")
            ));
        }
        if let Some(source) = &self.source {
            source.each(&format!("{field}.source"))?;
        }
        if let Some(find) = &self.find
            && find.trim().is_empty()
        {
            return Err(format!("{field}.find must not be empty"));
        }
        for (name, value) in [("min_lines", self.min_lines), ("max_lines", self.max_lines)] {
            if let Some(lines) = value
                && lines == 0
            {
                return Err(format!("{field}.{name} must be at least 1"));
            }
        }
        if let (Some(min), Some(max)) = (self.min_lines, self.max_lines)
            && min > max
        {
            return Err(format!("{field}: min_lines {min} is above max_lines {max}"));
        }
        if let Some(any) = &self.any {
            if any.is_empty() {
                return Err(format!("{field}.any must not be empty"));
            }
            for (index, filter) in any.iter().enumerate() {
                filter.check(&format!("{field}.any[{}]", index + 1))?;
            }
        }
        if let Some(not) = &self.not {
            not.check(&format!("{field}.not"))?;
        }
        Ok(())
    }
}

/// A route's `timeout_ms`: a number of milliseconds, or `false` for "until
/// dismissed".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageTimeout {
    UntilDismissed(bool),
    Ms(u64),
}

impl MessageTimeout {
    fn check(&self, field: &str) -> Result<(), String> {
        match self {
            Self::UntilDismissed(false) => Ok(()),
            Self::UntilDismissed(true) => Err(format!("{field} is false or a number of ms")),
            Self::Ms(ms) if (1..=MESSAGE_TIMEOUT_MS).contains(ms) => Ok(()),
            Self::Ms(ms) => Err(format!(
                "{field} is {ms}, expected 1 to {MESSAGE_TIMEOUT_MS} or false"
            )),
        }
    }
}

/// What a route does with the messages its filter catches: `skip` shows none,
/// `stop = false` lets a later route take over, `timeout_ms` holds a shown
/// message up, and the rest are the options of the view it names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MessageRouteOpts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<MessageTimeout>,
    #[serde(flatten)]
    pub view: serde_json::Map<String, serde_json::Value>,
}

impl MessageRouteOpts {
    fn check(&self, field: &str) -> Result<(), String> {
        if let Some(timeout) = self.timeout_ms {
            timeout.check(&format!("{field}.timeout_ms"))?;
        }
        Ok(())
    }
}

/// One route of `rb.opt.ui.messages.routes`: the first whose filter holds
/// wins, unless its opts say `stop = false`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRoute {
    #[serde(default)]
    pub filter: MessageFilter,
    pub view: Option<String>,
    #[serde(default)]
    pub opts: MessageRouteOpts,
}

impl MessageRoute {
    fn check(&self, field: &str) -> Result<(), String> {
        self.filter.check(&format!("{field}.filter"))?;
        if let Some(view) = &self.view
            && view.trim().is_empty()
        {
            return Err(format!("{field}.view must not be empty"));
        }
        self.opts.check(&format!("{field}.opts"))
    }
}

/// `rb.opt.ui.messages`: the history ring and the routes of the message
/// core, `rb.ui.msg` ([runtime/doc/msg.md](../../../runtime/doc/msg.md)).
/// The routes replace the shipped defaults. `enabled = false` leaves the
/// host's notices to the native toast.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagesOptions {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_history")]
    pub history: u32,
    #[serde(default = "default_routes")]
    pub routes: Vec<MessageRoute>,
}

fn default_history() -> u32 {
    MESSAGES_HISTORY.default_u32()
}

fn default_enabled() -> bool {
    true
}

/// The routes every UI starts from: progress as one line, errors as toasts
/// that hold, a command's answer in the transcript, an echo nowhere (the
/// transcript already shows it), a steer notice nowhere, a long message in
/// a window, and everything else as a toast.
fn default_routes() -> Vec<MessageRoute> {
    let route = |filter: MessageFilter, view: &str, opts: MessageRouteOpts| MessageRoute {
        filter,
        view: Some(view.to_string()),
        opts,
    };
    let name = |value: &str| Some(OneOrMany::One(value.to_string()));
    vec![
        route(
            MessageFilter {
                kind: name("progress"),
                ..MessageFilter::default()
            },
            "mini",
            MessageRouteOpts::default(),
        ),
        route(
            MessageFilter {
                level: name("error"),
                ..MessageFilter::default()
            },
            "toast",
            MessageRouteOpts {
                timeout_ms: Some(MessageTimeout::Ms(TOAST_ERROR_MS)),
                ..MessageRouteOpts::default()
            },
        ),
        route(
            MessageFilter {
                kind: name("command"),
                ..MessageFilter::default()
            },
            "transcript",
            MessageRouteOpts::default(),
        ),
        route(
            MessageFilter {
                kind: name("echo"),
                ..MessageFilter::default()
            },
            "none",
            MessageRouteOpts::default(),
        ),
        route(
            MessageFilter {
                find: Some("^steer".into()),
                ..MessageFilter::default()
            },
            "none",
            MessageRouteOpts {
                skip: Some(true),
                ..MessageRouteOpts::default()
            },
        ),
        route(
            MessageFilter {
                min_lines: Some(6),
                ..MessageFilter::default()
            },
            "popup",
            MessageRouteOpts {
                timeout_ms: Some(MessageTimeout::UntilDismissed(false)),
                ..MessageRouteOpts::default()
            },
        ),
        route(
            MessageFilter::default(),
            "toast",
            MessageRouteOpts::default(),
        ),
    ]
}

/// How long the shipped error toast holds its message up.
pub const TOAST_ERROR_MS: u64 = 8_000;

impl Default for MessagesOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            history: MESSAGES_HISTORY.default_u32(),
            routes: default_routes(),
        }
    }
}

impl MessagesOptions {
    pub fn validate(&self) -> Result<(), String> {
        MESSAGES_HISTORY.check("ui.messages.history", u64::from(self.history))?;
        for (index, route) in self.routes.iter().enumerate() {
            route.check(&format!("ui.messages.routes[{}]", index + 1))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod message_tests {
    use super::*;

    fn check(source: &str) -> Result<(), String> {
        let value: MessagesOptions = match serde_json::from_str(source) {
            Ok(value) => value,
            Err(error) => return Err(error.to_string()),
        };
        value.validate()
    }

    #[test]
    fn the_default_is_valid_and_ends_in_a_catch_all_toast() {
        let default = MessagesOptions::default();
        default.validate().unwrap();
        assert!(default.enabled);
        assert_eq!(default.history, 500);
        let views: Vec<&str> = default
            .routes
            .iter()
            .map(|route| route.view.as_deref().unwrap_or("none"))
            .collect();
        assert_eq!(
            views,
            [
                "mini",
                "toast",
                "transcript",
                "none",
                "none",
                "popup",
                "toast"
            ]
        );
        assert_eq!(
            default.routes[1].opts.timeout_ms,
            Some(MessageTimeout::Ms(8_000))
        );
        assert_eq!(
            default.routes[5].opts.timeout_ms,
            Some(MessageTimeout::UntilDismissed(false))
        );
        assert_eq!(default.routes[4].opts.skip, Some(true));
    }

    #[test]
    fn a_route_takes_every_filter_field_and_its_options() {
        check(
            r#"{
                "history": 50,
                "routes": [
                    { "filter": { "kind": ["progress", "daemon"] }, "view": "none" },
                    { "filter": { "level": "warn", "min_level": "warn" }, "view": "toast",
                      "opts": { "timeout_ms": 8000 } },
                    { "filter": { "source": "daemon", "find": "^steer" }, "opts": { "skip": true } },
                    { "filter": { "min_lines": 6, "max_lines": 40, "any": [ { "kind": "echo" } ],
                                  "not": { "source": "plugin:git" } },
                      "view": "toast", "opts": { "stop": false, "timeout_ms": false, "where": "NE" } }
                ]
            }"#,
        )
        .unwrap();
    }

    #[test]
    fn a_filter_field_of_the_wrong_shape_is_named() {
        for (source, want) in [
            (
                r#"{ "routes": [ { "filter": { "kind": [] } } ] }"#,
                "routes[1].filter.kind",
            ),
            (
                r#"{ "routes": [ { "filter": { "level": "loud" } } ] }"#,
                "routes[1].filter.level",
            ),
            (
                r#"{ "routes": [ { "filter": { "min_level": "quiet" } } ] }"#,
                "routes[1].filter.min_level",
            ),
            (
                r#"{ "routes": [ { "filter": { "min_lines": 0 } } ] }"#,
                "routes[1].filter.min_lines",
            ),
            (
                r#"{ "routes": [ { "filter": { "find": "" } } ] }"#,
                "routes[1].filter.find",
            ),
            (
                r#"{ "routes": [ { "filter": { "any": [] } } ] }"#,
                "routes[1].filter.any",
            ),
            (
                r#"{ "routes": [ { "opts": { "timeout_ms": 0 } } ] }"#,
                "routes[1].opts.timeout_ms",
            ),
            (r#"{ "history": 10001 }"#, "ui.messages.history"),
        ] {
            let error = check(source).unwrap_err();
            assert!(error.contains(want), "{source}: {error}");
        }
    }

    #[test]
    fn an_unknown_field_is_refused() {
        for source in [
            r#"{ "history": 5, "depth": 3 }"#,
            r#"{ "routes": [ { "filter": { "event": "msg" } } ] }"#,
        ] {
            assert!(check(source).is_err(), "{source}");
        }
    }
}
