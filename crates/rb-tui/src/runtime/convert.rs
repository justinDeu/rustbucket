//! The UI model's conversions to ratatui types. The model files
//! (`layout.rs`, `render_tree.rs`, `theme.rs`) describe the UI; turning
//! it into terminal types happens here, beside the code that draws it.

use crate::layout::PanelConstraint;
use crate::render_tree::StackConstraint;
use crate::theme::{ThemeRegistry, UiColor, UiStyle};
use ratatui::style::Color;

impl PanelConstraint {
    /// Solve a constraint into a ratatui Constraint given available space.
    pub fn to_ratatui(&self) -> ratatui::layout::Constraint {
        match self {
            PanelConstraint::Grow(_) => ratatui::layout::Constraint::Min(0),
            PanelConstraint::Fixed(h) => ratatui::layout::Constraint::Length(*h),
            PanelConstraint::Percent(p) => ratatui::layout::Constraint::Percentage(*p),
        }
    }
}

impl StackConstraint {
    /// Solve into a ratatui constraint for the stack's main axis.
    pub fn to_ratatui(&self) -> ratatui::layout::Constraint {
        match self {
            StackConstraint::Grow(w) => ratatui::layout::Constraint::Fill((*w).max(1)),
            StackConstraint::Fixed(n) => ratatui::layout::Constraint::Length(*n),
            StackConstraint::Percent(p) => ratatui::layout::Constraint::Percentage(*p),
        }
    }
}

/// What a frame stands on: the active theme's palette `bg` and `fg` as
/// terminal colors. A cell no style colored takes them, as Neovim's `Normal`
/// does. `transparent` leaves the background to the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ground {
    pub bg: Option<ratatui::style::Color>,
    pub fg: Option<ratatui::style::Color>,
    pub transparent: bool,
}

impl ThemeRegistry {
    /// The active theme's ground. A color that resolves to the terminal's
    /// own (`reset`, a bad hex) counts as unset.
    pub(crate) fn ground(&self) -> Ground {
        let color = |key| {
            self.base_color(key)
                .filter(|c| *c != ratatui::style::Color::Reset)
        };
        Ground {
            bg: color("bg"),
            fg: color("fg"),
            transparent: self.transparent(),
        }
    }

    /// Convert a UiStyle to a ratatui Style.    /// The ratatui style of `name`, cached until the registry changes.
    pub fn to_ratatui_style(&self, name: &str) -> ratatui::style::Style {
        if let Some(hit) = self.cache.borrow().rat.get(name) {
            return *hit;
        }
        let ui_style = self.resolve_style(name);
        let style = self.ui_style_to_ratatui(&ui_style, name);
        let mut cache = self.cache.borrow_mut();
        if cache.rat.len() >= 4096 {
            cache.rat.clear();
        }
        cache.rat.insert(name.to_string(), style);
        style
    }

    /// Convert a UiStyle to ratatui Style. `what` names the style in the
    /// report of a color word nothing names.
    pub fn ui_style_to_ratatui(&self, style: &UiStyle, what: &str) -> ratatui::style::Style {
        let mut rat_style = ratatui::style::Style::default();

        if let Some(fg) = &style.fg {
            rat_style = rat_style.fg(self.color_to_ratatui(fg, what));
        }
        if let Some(bg) = &style.bg {
            rat_style = rat_style.bg(self.color_to_ratatui(bg, what));
        }
        if let Some(sp) = &style.sp {
            rat_style = rat_style.underline_color(self.color_to_ratatui(sp, what));
        }
        if style.bold {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::BOLD);
        }
        if style.italic {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::ITALIC);
        }
        if style.underline {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::UNDERLINED);
        }
        if style.dim {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::DIM);
        }
        if style.reverse {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::REVERSED);
        }
        if style.blink {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::SLOW_BLINK);
        }
        if style.strike {
            rat_style = rat_style.add_modifier(ratatui::style::Modifier::CROSSED_OUT);
        }

        rat_style
    }

    /// The terminal color of a style's color. A name nothing resolves is
    /// reported once per theme and draws as the terminal's own color.
    fn color_to_ratatui(&self, color: &UiColor, what: &str) -> Color {
        self.resolve_color(color).unwrap_or_else(|| {
            if let UiColor::Name(word) = color {
                self.note_unknown_word(word, what);
            }
            Color::Reset
        })
    }

    /// A render node's color word (`fg`/`bg` of a span: `#rrggbb`, a name
    /// or `ansi:N`) as a ratatui color. The statusline's powerline
    /// separators carry their neighbouring segments' backgrounds this way. A
    /// word nothing names is reported once and draws as `Reset`.
    pub(crate) fn word_color(&self, word: &str) -> Color {
        self.resolve_word(word).unwrap_or_else(|| {
            self.note_unknown_word(word, "a render node");
            Color::Reset
        })
    }
}
