//! `/inspect`: the crosshair over the painted screen and the float it opens
//! on a cell. While an inspection runs, the frame's entry point records a
//! `(src, style)` grid ([`super::inspection`]); the crosshair reads it back,
//! so the float can name every paint under the cell — the style stack with
//! each group's layer and link chain, and the surface, hook, owner and
//! timings of the hook that drew it.
//!
//! The overlay is native, like the question card: the report it shows comes
//! from the Rust registries, and a frame that does not inspect builds no
//! grid at all.

use super::inspection::StyleGrid;
use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Position;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// An inspection run: `/inspect` on, until Esc leaves it.
#[derive(Debug, Default)]
pub struct Inspection {
    /// The crosshair, in screen cells.
    pub x: u16,
    pub y: u16,
    /// Whether a frame has placed the crosshair yet: it starts at the middle
    /// of the screen, whose size the first recorded frame tells.
    placed: bool,
    /// The screen size of the last recorded frame, to clamp moves to.
    width: u16,
    height: u16,
    /// What the last frame painted, cell by cell, while inspecting.
    pub(crate) grid: Option<StyleGrid>,
    /// The cell report float: its scroll offset. `None` while only the
    /// crosshair shows.
    pub float: Option<InspectFloat>,
}

/// The float's own state.
#[derive(Clone, Copy, Debug, Default)]
pub struct InspectFloat {
    /// The first report row in view.
    pub scroll: u16,
}

impl TuiRuntime {
    // -- state ------------------------------------------------------------

    /// `/inspect`: begin an inspection, or end one already running.
    pub(crate) fn inspection_toggle(&mut self) {
        if self.surface.inspection.take().is_some() {
            return;
        }
        self.surface.inspection = Some(Inspection::default());
    }

    /// Leave the inspection, float and all.
    pub(crate) fn inspection_off(&mut self) {
        self.surface.inspection = None;
    }

    fn inspect_move(&mut self, dx: i32, dy: i32) {
        let Some(inspect) = self.surface.inspection.as_mut() else {
            return;
        };
        let clamp = |at: i32, most: u16| at.clamp(0, i32::from(most.saturating_sub(1))) as u16;
        inspect.x = clamp(i32::from(inspect.x) + dx, inspect.width.max(1));
        inspect.y = clamp(i32::from(inspect.y) + dy, inspect.height.max(1));
    }

    // -- keys -------------------------------------------------------------

    /// The inspection's modal keys: movement and the float. Every key is
    /// taken — an inspection is a look, not an edit.
    pub(super) fn handle_inspect_key(&mut self, key: KeyEvent) -> LoopControl {
        if key.kind == KeyEventKind::Release {
            return LoopControl::Continue;
        }
        let float_open = self
            .surface
            .inspection
            .as_ref()
            .is_some_and(|inspect| inspect.float.is_some());
        match key.code {
            KeyCode::Char('h') | KeyCode::Left if !float_open => self.inspect_move(-1, 0),
            KeyCode::Char('l') | KeyCode::Right if !float_open => self.inspect_move(1, 0),
            KeyCode::Char('j') | KeyCode::Down => {
                if float_open {
                    self.inspect_float_scroll(1);
                } else {
                    self.inspect_move(0, 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if float_open {
                    self.inspect_float_scroll(-1);
                } else {
                    self.inspect_move(0, -1);
                }
            }
            KeyCode::Enter if !float_open => {
                if let Some(inspect) = self.surface.inspection.as_mut() {
                    inspect.float = Some(InspectFloat::default());
                }
            }
            KeyCode::Char('q') => self.inspection_off(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.inspection_off()
            }
            KeyCode::Esc => {
                // The float closes first; a second Esc leaves the inspection.
                let close_float_only = self
                    .surface
                    .inspection
                    .as_mut()
                    .is_some_and(|inspect| inspect.float.take().is_some());
                if !close_float_only {
                    self.inspection_off();
                }
            }
            _ => {}
        }
        LoopControl::Continue
    }

    fn inspect_float_scroll(&mut self, by: i32) {
        if let Some(scroll) = self
            .surface
            .inspection
            .as_mut()
            .and_then(|inspect| inspect.float.as_mut())
            .map(|float| &mut float.scroll)
        {
            *scroll = (*scroll as i32 + by).max(0) as u16;
        }
    }

    // -- mouse ------------------------------------------------------------

    /// A mouse event while inspecting: a click or drag moves the crosshair
    /// and takes the event, the wheel scrolls the open float. `None` hands
    /// the event on.
    pub(super) fn inspect_mouse(&mut self, mouse: MouseEvent) -> Option<bool> {
        let inspecting = self.surface.inspection.is_some();
        if !inspecting {
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_) => {
                if let Some(inspect) = self.surface.inspection.as_mut() {
                    inspect.x = mouse.column;
                    inspect.y = mouse.row;
                }
                Some(true)
            }
            MouseEventKind::ScrollDown => {
                self.inspect_float_scroll(1);
                Some(true)
            }
            MouseEventKind::ScrollUp => {
                self.inspect_float_scroll(-1);
                Some(true)
            }
            _ => Some(true),
        }
    }

    // -- painting ---------------------------------------------------------

    /// Take the frame's grid and draw the crosshair and the open float over
    /// the finished frame. The overlay itself paints after the recording
    /// ended, so it never lands in the grid it shows.
    pub(super) fn paint_inspection(
        &mut self,
        frame: &mut ratatui::Frame,
        screen: Rect,
        grid: Option<StyleGrid>,
    ) {
        let (x, y) = {
            let Some(inspect) = self.surface.inspection.as_mut() else {
                return;
            };
            inspect.width = screen.width;
            inspect.height = screen.height;
            if !inspect.placed && screen.width > 0 && screen.height > 0 {
                inspect.x = screen.width / 2;
                inspect.y = screen.height / 2;
                inspect.placed = true;
            }
            inspect.x = inspect.x.min(screen.width.saturating_sub(1));
            inspect.y = inspect.y.min(screen.height.saturating_sub(1));
            inspect.grid = grid;
            (inspect.x, inspect.y)
        };
        let cell = Position { x, y };
        let themes = self.lua.registries.themes.lock().unwrap();
        let guide = themes.to_ratatui_style("ui.inspect.guide");
        if screen.width > 0 {
            frame
                .buffer_mut()
                .set_style(Rect::new(screen.x, y, screen.width, 1), guide);
        }
        if screen.height > 0 {
            frame
                .buffer_mut()
                .set_style(Rect::new(x, screen.y, 1, screen.height), guide);
        }
        let marker = themes.to_ratatui_style("ui.inspect.cell");
        frame.buffer_mut().set_style(Rect::new(x, y, 1, 1), marker);
        drop(themes);
        if self
            .surface
            .inspection
            .as_ref()
            .is_some_and(|inspect| inspect.float.is_some())
        {
            let report = self.inspect_cell_report(cell);
            self.paint_inspect_float(frame, screen, &report);
        }
    }

    /// The float: chrome like the question card's, and the report's rows.
    fn paint_inspect_float(
        &mut self,
        frame: &mut ratatui::Frame,
        screen: Rect,
        report: &[Line<'static>],
    ) {
        let themes = self.lua.registries.themes.lock().unwrap();
        let width = screen
            .width
            .saturating_sub(4)
            .clamp(40, 90)
            .min(screen.width);
        let room = width.saturating_sub(4) as usize;
        if room < 20 || screen.height < 6 {
            return;
        }
        let body_room = (usize::from(screen.height) / 2)
            .max(4)
            .min(report.len().max(1));
        let scroll = {
            let Some(inspect) = self.surface.inspection.as_mut() else {
                return;
            };
            let Some(float) = inspect.float.as_mut() else {
                return;
            };
            let most = report.len().saturating_sub(body_room) as u16;
            float.scroll = float.scroll.min(most);
            float.scroll as usize
        };
        let visible: Vec<Line<'static>> = report
            .iter()
            .skip(scroll)
            .take(body_room)
            .cloned()
            .collect();
        let height = (visible.len() as u16 + 2).min(screen.height);
        let rect = Rect {
            x: screen.x + screen.width.saturating_sub(width) / 2,
            y: screen.y + screen.height.saturating_sub(height) / 2,
            width,
            height,
        };
        super::inspection::region("overlay", "inspect", rect);
        let (x, y) = self
            .surface
            .inspection
            .as_ref()
            .map(|inspect| (inspect.x, inspect.y))
            .unwrap_or((0, 0));
        let span = |text: String| crate::render_tree::LineNode {
            id: None,
            spans: vec![crate::render_tree::TextNode {
                id: None,
                text,
                style: None,
                fg: None,
                bg: None,
                min_width: None,
                caret: false,
            }],
            style: None,
            align: Default::default(),
            fill: None,
        };
        let title = span(format!("inspect {x},{y}"));
        let footer = span("hjkl move · Enter open · Esc close".to_string());
        let border = crate::win_geometry::WinBorder::Rounded;
        let chrome = super::overlay::WinChrome {
            border: &border,
            title: Some(&title),
            title_pos: Default::default(),
            footer: Some(&footer),
            footer_pos: Default::default(),
            normal: "ui.inspect.float",
            border_style: "ui.border",
            title_style: "ui.inspect.title",
            footer_style: "ui.footer",
            focused: true,
            focus_border: None,
            padded: false,
        };
        let rects = crate::win_geometry::chrome_rects(
            rect,
            &border,
            crate::win_geometry::Padding {
                top: 0,
                right: 1,
                bottom: 0,
                left: 1,
            },
            true,
            true,
        );
        super::overlay::paint_window(frame, &rects, &chrome, &themes);
        frame.render_widget(Paragraph::new(visible), rects.inner);
    }

    // -- the report -------------------------------------------------------

    /// The float's rows for the cell under the crosshair: where the cell is,
    /// then the paint stack top first, each paint's style with the layer and
    /// link chain `rb.ui.hl.inspect` reports, and the surface, hook, owner
    /// and timings of the hook that drew it.
    pub(super) fn inspect_cell_report(&self, cell: Position) -> Vec<Line<'static>> {
        let themes = self.lua.registries.themes.lock().unwrap();
        let surfaces = self.lua.registries.surfaces.lock().unwrap();
        let mut out: Vec<Line<'static>> = Vec::new();

        // Where the cell is: the topmost window, else the panel, else the
        // runtime's own chrome.
        let place = if let Some(id) = self.lua_ui.windows.topmost_at(cell) {
            format!("window {id}")
        } else {
            let panel = self
                .render_cache
                .areas
                .iter()
                .find(|(_, rect)| rect.width > 0 && rect.height > 0 && rect.contains(cell))
                .map(|(id, _)| id.clone());
            match panel {
                Some(id) => format!("panel {id}"),
                None => "the runtime's chrome".to_string(),
            }
        };
        out.push(Line::from(Span::styled(
            place,
            themes.to_ratatui_style("ui.inspect.title"),
        )));

        let Some(inspect) = self.surface.inspection.as_ref() else {
            return out;
        };
        let (x, y) = (inspect.x, inspect.y);
        let paints = inspect
            .grid
            .as_ref()
            .map(|grid| grid.at(x, y).to_vec())
            .unwrap_or_default();
        if paints.is_empty() {
            out.push(Line::from(Span::styled(
                "no named paint here (native paint or background)",
                themes.to_ratatui_style("ui.inspect.dim"),
            )));
            return out;
        }
        let text = themes.to_ratatui_style("ui.inspect.text");
        let dim = themes.to_ratatui_style("ui.inspect.dim");
        let accent = themes.to_ratatui_style("ui.inspect.accent");
        let rows = surfaces.hook_rows();
        // The stack shows top first: what the cell looks like is its topmost
        // paint, and the rest shows through only where it paints nothing.
        for (at, paint) in paints.iter().enumerate().rev() {
            let head = match &paint.src {
                Some(src) => format!("{}  {src}", number(at)),
                None => format!("{}  the runtime", number(at)),
            };
            out.push(Line::from(Span::styled(head, accent)));
            if let Some(src) = &paint.src {
                out.extend(self.hook_rows_of(&surfaces, src, &rows, dim));
            }
            if let Some(style) = &paint.style {
                out.extend(style_rows(&themes, style, text, dim));
            }
        }
        out
    }

    /// The surface, option path and timings of the hook a `src` names.
    fn hook_rows_of(
        &self,
        surfaces: &std::sync::MutexGuard<'_, crate::surface::SurfaceRegistry>,
        src: &str,
        rows: &[crate::surface::HookRow],
        dim: Style,
    ) -> Vec<Line<'static>> {
        let hook = parse_hook_identity(src);
        let mut out = Vec::new();
        // A replacement runs as a chain step named after its surface.
        if !hook.name.contains('.')
            && let Some(spec) = surfaces.surface(hook.name)
        {
            let owner = surfaces
                .replacement(&spec.id)
                .map(|held| held.owner.key())
                .or_else(|| hook.owner.map(str::to_string))
                .unwrap_or_else(|| "host".to_string());
            out.push(Line::from(Span::styled(
                format!(
                    "  replacement of {} by {}  surface v{}  option rb.opt.ui.{}",
                    spec.id, owner, spec.version, spec.id
                ),
                dim,
            )));
            if let Some(stats) = surfaces.replacement_stats(&spec.id) {
                out.push(Line::from(Span::styled(
                    format!(
                        "  {} calls  {} max  {} over budget{}",
                        stats.calls,
                        format_us(stats.max_us),
                        stats.over_budget,
                        if stats.failure.disabled_for_this_build {
                            "  disabled"
                        } else {
                            ""
                        },
                    ),
                    dim,
                )));
            }
            return out;
        }
        let Some((spec, decl)) = surfaces.hook_decl(hook.name) else {
            out.push(Line::from(Span::styled(
                format!("  unknown hook {}", hook.name),
                dim,
            )));
            return out;
        };
        let replaced = surfaces
            .replacement(&spec.id)
            .map(|held| format!("  replaced by {}", held.owner.key()))
            .unwrap_or_default();
        out.push(Line::from(Span::styled(
            format!(
                "  surface {} v{}  option rb.opt.ui.{}  owner {}{}",
                spec.id,
                spec.version,
                spec.id,
                spec.owner.key(),
                replaced
            ),
            dim,
        )));
        // The entry that ran: owners stack on one (name, key), so the
        // identity's owner picks the row (the host owner is left out of it).
        let key = hook.key.unwrap_or("*");
        let owner = hook.owner.unwrap_or("host");
        let entry = rows
            .iter()
            .find(|row| row.name == hook.name && row.key == key && row.owner == owner)
            .map(|row| {
                format!(
                    "  hook {} [{}] v{}  {} calls  {} max  {} over budget{}",
                    row.name,
                    row.key,
                    row.version,
                    row.calls,
                    format_us(row.max_us),
                    row.over_budget,
                    if row.disabled {
                        "  disabled"
                    } else if row.last_error.is_empty() {
                        ""
                    } else {
                        "  last error set"
                    },
                )
            })
            .unwrap_or_else(|| {
                format!(
                    "  hook {} [{}] {} — not registered now",
                    hook.name,
                    key,
                    decl.class.as_str(),
                )
            });
        out.push(Line::from(Span::styled(entry, dim)));
        out
    }
}

/// `1`, `2`, … the stack's depth labels, counted from the bottom so the
/// topmost paint keeps its number across the stack.
fn number(at: usize) -> String {
    (at + 1).to_string()
}

/// The rows one style name adds: each part of a `+` stack on its own line,
/// with the layer and link chain of its resolution and the spec that won.
fn style_rows(
    themes: &std::sync::MutexGuard<'_, ThemeRegistry>,
    style: &str,
    text: Style,
    dim: Style,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for part in style.split('+') {
        let resolution = themes.resolve_hl(part);
        let layer = resolution
            .layer
            .map(|layer| layer.as_str())
            .unwrap_or("no layer");
        let chain = if resolution.chain.len() > 1 {
            format!("  {}", resolution.chain.join(" -> "))
        } else {
            String::new()
        };
        out.push(Line::from(vec![
            Span::styled(format!("  {part}"), text),
            Span::styled(format!("  {layer}{chain}"), dim),
        ]));
        if resolution.cycle {
            out.push(Line::from(Span::styled(
                "    the chain cycles and draws as the plain style",
                dim,
            )));
            continue;
        }
        let pairs: Vec<String> = crate::lua::hl_spec_pairs(&resolution.spec)
            .into_iter()
            .map(|(key, pair)| match pair {
                crate::lua::HlPair::Color(value) => format!("{key} {value}"),
                crate::lua::HlPair::Flag(on) => format!("{key}{}", if on { "" } else { "=false" }),
            })
            .collect();
        if !pairs.is_empty() {
            out.push(Line::from(Span::styled(
                format!("    {}", pairs.join("  ")),
                dim,
            )));
        }
    }
    out
}

/// `demo.card[shell] (plugin:demo)` — the `src` tag the hook wrapper sets —
/// back into its hook name, key and owner. The host owner and the `*` key
/// are what the identity left out.
fn parse_hook_identity(src: &str) -> HookRef<'_> {
    let (identity, owner) = match src.rsplit_once(" (") {
        Some((identity, rest)) => (identity, Some(rest.strip_suffix(')').unwrap_or(rest))),
        None => (src, None),
    };
    let (name, key) = match identity.strip_suffix(']') {
        Some(rest) => rest
            .rsplit_once('[')
            .map_or((identity, None), |(name, key)| (name, Some(key))),
        None => (identity, None),
    };
    HookRef { name, key, owner }
}

/// The parts of a hook identity.
struct HookRef<'a> {
    name: &'a str,
    key: Option<&'a str>,
    owner: Option<&'a str>,
}

/// A duration as the report shows it: whole microseconds under a millisecond,
/// one decimal above.
fn format_us(us: u64) -> String {
    if us >= 1_000 {
        format!("{:.1}ms", us as f64 / 1_000.0)
    } else {
        format!("{us}µs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_round_trips_into_its_hook_key_and_owner() {
        let hook = parse_hook_identity("demo.card[shell] (plugin:demo)");
        assert_eq!(hook.name, "demo.card");
        assert_eq!(hook.key, Some("shell"));
        assert_eq!(hook.owner, Some("plugin:demo"));

        let wildcard = parse_hook_identity("demo.row (user)");
        assert_eq!(wildcard.name, "demo.row");
        assert_eq!(wildcard.key, None);
        assert_eq!(wildcard.owner, Some("user"));

        let host = parse_hook_identity("tool.card[shell]");
        assert_eq!(host.name, "tool.card");
        assert_eq!(host.key, Some("shell"));
        assert_eq!(host.owner, None);

        let plain = parse_hook_identity("spinner.row");
        assert_eq!(plain.name, "spinner.row");
        assert_eq!(plain.key, None);
        assert_eq!(plain.owner, None);
    }

    #[test]
    fn durations_show_whole_microseconds_until_a_millisecond() {
        assert_eq!(format_us(842), "842µs");
        assert_eq!(format_us(1_842), "1.8ms");
    }
}
