//! Diagram layout is cached by Markdown like other blocks. The helper
//! renders off the UI thread. Only this final paint pass speaks graphics.
use super::*;
use image::DynamicImage;
use ratatui::{
    style::{Color, Modifier, Style},
    widgets::{Clear, Paragraph},
};
use ratatui_image::picker::ProtocolType;
use rb_schema::diagrams::{Diagrams, Display};
use sha2::{Digest, Sha256};
use std::io::IsTerminal;
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex},
};

mod kitty;
mod raster;
mod tmux;
use raster::{Placement, Raster};

const MAX_INLINE_ROWS: u16 = 64;

#[derive(Clone)]
pub(crate) enum Preview {
    Loading,
    Evicted,
    Failed(String),
    Text(String),
    Picture(Arc<DynamicImage>),
}

#[derive(Default)]
struct Results {
    entries: HashMap<String, Preview>,
    changed: bool,
    order: std::collections::VecDeque<(String, usize)>,
    bytes: usize,
}

impl Results {
    // Keep a small marker for evicted previews. An inline reflow must not
    // requeue the entire history when it exceeds the pixel budget.
    fn finish(&mut self, id: String, value: Preview) {
        let size = match &value {
            Preview::Picture(image) => image.as_bytes().len(),
            Preview::Text(text) => text.len(),
            _ => 0,
        };
        while self.bytes + size > 96 * 1024 * 1024 || self.order.len() >= 32 {
            let Some((old, bytes)) = self.order.pop_front() else {
                break;
            };
            self.bytes -= bytes;
            self.entries.insert(old, Preview::Evicted);
        }
        self.order.push_back((id.clone(), size));
        self.bytes += size;
        self.entries.insert(id, value);
        self.changed = true;
    }
}

#[derive(Default)]
pub(crate) struct Cache {
    options: serde_json::Value,
    pub caps: Diagrams,
    pub protocol: String,
    pub dark: bool,
    cells: Option<(u16, u16)>,
    tmux: Option<tmux::Client>,
    row_limit: u16,
    results: Arc<Mutex<Results>>,
    limit: Option<Arc<tokio::sync::Semaphore>>,
    pub ready: Arc<tokio::sync::Notify>,
}

impl Cache {
    pub fn rows(&self, width: u16, pic: &DynamicImage) -> u16 {
        let (cw, ch) = self.cells.unwrap_or((9, 19));
        let rows = f64::from(width) * f64::from(cw) * f64::from(pic.height())
            / (f64::from(ch) * f64::from(pic.width()));
        (rows.ceil() as u16).clamp(3, self.row_limit.max(3))
    }
    pub fn configure(&mut self, value: serde_json::Value) {
        self.options = value;
    }
    fn graphics_allowed(&self) -> bool {
        matches!(
            self.options["display"].as_str().unwrap_or("auto"),
            "auto" | "kitty" | "iterm2" | "sixel"
        ) && (self.options["mermaid"] != false || self.options["excalidraw"] != false)
    }
    pub(crate) fn update(&mut self, graphics: Option<String>) {
        let mode = self.options["display"].as_str().unwrap_or("auto");
        let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .is_none_or(|l| l.to_lowercase().contains("utf"));
        let display = if graphics.is_some() && self.graphics_allowed() {
            Display::Graphics
        } else if mode == "ascii"
            || (mode == "auto" && (!utf8 || std::env::var("TERM").as_deref() == Ok("dumb")))
        {
            Display::Ascii
        } else {
            Display::Unicode
        };
        self.caps = Diagrams {
            display,
            mermaid: mode != "source" && self.options["mermaid"] != false,
            excalidraw: mode != "source" && self.options["excalidraw"] != false,
            review: self.options["review"] != false,
            tmux_blocked: self.tmux == Some(tmux::Client::Blocked) && self.graphics_allowed(),
        };
        self.protocol = match display {
            Display::Graphics => graphics.unwrap_or_default(),
            Display::Ascii => "ASCII".into(),
            Display::Unicode => "Unicode".into(),
        };
    }
    pub fn health(&self) -> Vec<String> {
        let caps = self.caps;
        let scene = if !caps.excalidraw {
            "disabled"
        } else if caps.scenes() {
            "graphics"
        } else {
            "source and export only"
        };
        let mut lines = vec![format!("Terminal · {}", self.protocol)];
        if let Some(client) = &self.tmux {
            lines.push(client.health().to_owned());
        }
        lines.extend([
            format!(
                "Mermaid · {}",
                if caps.mermaid { "enabled" } else { "disabled" }
            ),
            format!("Excalidraw · {scene}"),
            format!(
                "Draft review · {}",
                if caps.review && caps.scenes() {
                    "available to vision models"
                } else {
                    "off"
                }
            ),
            "Local export · SVG, PNG, JPEG and editable source".to_owned(),
        ]);
        lines
    }
    pub fn get(&mut self, lang: &str, source: &str) -> Option<(String, Preview)> {
        self.preview(lang, source, false)
    }
    fn preview(&mut self, lang: &str, source: &str, viewer: bool) -> Option<(String, Preview)> {
        if !matches!(lang, "mermaid" | "excalidraw")
            || (lang == "mermaid" && !self.caps.mermaid)
            || (lang == "excalidraw" && !self.caps.excalidraw)
        {
            return None;
        }
        if lang == "excalidraw" && !self.caps.scenes() {
            return Some((
                String::new(),
                Preview::Failed("Text terminal · open /diagrams for source or export".into()),
            ));
        }
        let format = match self.caps.display {
            Display::Ascii => "ascii",
            Display::Unicode => "unicode",
            Display::Graphics if self.dark => "dark",
            Display::Graphics => "png",
        };
        let key = format!("{}-{format}", handle(lang, source));
        let mut results = self.results.lock().unwrap();
        if let Some(value) = results.entries.get(&key)
            && !(viewer && matches!(value, Preview::Evicted))
        {
            return Some((key, value.clone()));
        }
        if source.len() > rb_diagrams::MAX_SOURCE
            || results
                .entries
                .values()
                .filter(|p| matches!(p, Preview::Loading))
                .count()
                >= 32
        {
            return Some((
                key,
                Preview::Failed("Preview limit reached · source available".into()),
            ));
        }
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let limit = self
            .limit
            .get_or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(2)))
            .clone();
        results.entries.insert(key.clone(), Preview::Loading);
        let (lang, src, id, store, ready) = (
            lang.to_owned(),
            source.to_owned(),
            key.clone(),
            self.results.clone(),
            self.ready.clone(),
        );
        handle.spawn(async move {
            let Ok(_permit) = limit.acquire().await else {
                return;
            };
            if Arc::strong_count(&store) == 1 {
                return;
            }
            let made = tokio::task::spawn_blocking(move || -> Result<Preview> {
                let bytes = rb_diagrams::convert(&lang, &src, format)?;
                if matches!(format, "ascii" | "unicode") {
                    anyhow::ensure!(bytes.len() < 128 * 1024, "text diagram too large");
                    return Ok(Preview::Text(String::from_utf8(bytes)?));
                }
                let pixels = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png)?;
                Ok(Preview::Picture(Arc::new(pixels)))
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Interrupted")));
            let mut results = store.lock().unwrap();
            let value = made.unwrap_or_else(|err| Preview::Failed(err.to_string()));
            results.finish(id, value);
            ready.notify_one();
        });
        Some((key, Preview::Loading))
    }
    fn changed(&self) -> bool {
        std::mem::take(&mut self.results.lock().unwrap().changed)
    }
}

#[derive(Default)]
pub(super) struct Surface {
    kind: Option<ProtocolType>,
    cells: Option<(u16, u16)>,
    via_tmux: bool,
    capture: bool,
    pictures: Vec<(Rect, Arc<DynamicImage>)>,
    rasters: raster::Cache,
    copying: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    visible: Vec<Placement>,
    presented: Vec<Placement>,
    viewport_top: Option<u64>,
    pub(super) settle_at: Option<Instant>,
    viewer: Option<Viewer>,
    actions: Vec<(Rect, String, char)>,
}

#[derive(Clone)]
struct Mark {
    key: String,
    row: u16,
    total: u16,
    area: Rect,
}
thread_local! {
    static MARKS: RefCell<Vec<Mark>> = const { RefCell::new(Vec::new()) };
    static BUTTONS: RefCell<Vec<(Rect, String, char)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn handle(lang: &str, source: &str) -> String {
    let mut id = format!(
        "{:x}",
        Sha256::new()
            .chain_update(lang)
            .chain_update(source.trim_end())
            .finalize()
    );
    id.truncate(24);
    id
}

pub(super) fn mark(spans: &[crate::render_tree::TextNode], area: Rect) {
    let mut x = area.x;
    for s in spans {
        if let Some((verb, id)) =
            s.id.as_deref()
                .and_then(|s| s.strip_prefix("diagram-action/"))
                .and_then(|s| s.split_once('/'))
            && matches!(verb, "v" | "c" | "e")
            && x < area.right()
        {
            let w = crate::text::width(&s.text).min(usize::from(area.right() - x)) as u16;
            BUTTONS.with_borrow_mut(|items| {
                items.push((
                    Rect::new(x, area.y, w, 1),
                    id.into(),
                    verb.as_bytes()[0] as char,
                ))
            });
        }
        if let Some(id) = s.id.as_deref().and_then(|s| s.strip_prefix("diagram/")) {
            let mut parts = id.split('/');
            if let (Some(key), Some(row), Some(total)) = (
                parts.next(),
                parts.next().and_then(|s| s.parse::<u16>().ok()),
                parts.next().and_then(|s| s.parse::<u16>().ok()),
            ) && (1..=MAX_INLINE_ROWS).contains(&total)
                && row < total
                && x < area.right()
            {
                MARKS.with_borrow_mut(|marks| {
                    marks.push(Mark {
                        key: key.into(),
                        row,
                        total,
                        area: Rect::new(x, area.y, area.right() - x, 1),
                    })
                });
            }
        }
        x = x.saturating_add(crate::text::width(&s.text).min(65535) as u16);
    }
}

// Never send a query to stdin. An unanswered query could steal the
// user's first key, and probing through tmux can change pane settings.
fn protocol(mode: &str, term: &str, program: &str) -> Option<ProtocolType> {
    use ProtocolType::*;
    if term.starts_with("tmux") || term.starts_with("screen") || term == "dumb" || program == "tmux"
    {
        return None;
    }
    match mode {
        "kitty" => Some(Kitty),
        "sixel" => Some(Sixel),
        "iterm2" => Some(Iterm2),
        "auto" if matches!(term, "xterm-kitty" | "xterm-ghostty") || program == "ghostty" => {
            Some(Kitty)
        }
        "auto" if matches!(program, "iTerm.app" | "WezTerm") => Some(Iterm2),
        "auto" if term.contains("sixel") || program == "mintty" => Some(Sixel),
        _ => None,
    }
}

fn valid_cell(&(w, h): &(u16, u16)) -> bool {
    (1..=100).contains(&w) && (1..=200).contains(&h)
}

fn local_cell() -> Option<(u16, u16)> {
    crossterm::terminal::window_size()
        .ok()
        .and_then(|s| {
            Some((
                s.width.checked_div(s.columns)?,
                s.height.checked_div(s.rows)?,
            ))
        })
        .filter(valid_cell)
}

impl TuiRuntime {
    pub(super) async fn probe_graphics(&mut self) {
        let term = std::env::var("TERM").unwrap_or_default();
        let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
        let mode = {
            let cache = self.lua.diagrams.lock().unwrap();
            cache.graphics_allowed().then(|| {
                cache.options["display"]
                    .as_str()
                    .unwrap_or("auto")
                    .to_owned()
            })
        };
        if let Some(mode) = mode
            && std::io::stdout().is_terminal()
            && std::io::stdin().is_terminal()
            && std::env::var_os("STY").is_none()
            && term != "dumb"
        {
            if std::env::var_os("TMUX").is_some() {
                let client = tmux::detect(&mode).await;
                if let tmux::Client::Ready(cells) = client {
                    self.diagrams.kind = Some(ProtocolType::Kitty);
                    self.diagrams.via_tmux = true;
                    self.diagrams.cells = cells.or_else(local_cell);
                } else if client == tmux::Client::Blocked {
                    self.host_notice(super::lua_ui::HostNotice::notify(crate::lua::Toast {
                        text: "tmux passthrough is off. Diagrams use text. See /health → UI."
                            .into(),
                        level: crate::lua::ToastLevel::Warn,
                        timeout_ms: Some(8000),
                        desktop: false,
                        source: "ui".into(),
                    }));
                }
                self.lua.diagrams.lock().unwrap().tmux = Some(client);
            } else {
                self.diagrams.kind = protocol(&mode, &term, &program);
                self.diagrams.cells = local_cell();
            }
        }
        self.diagram_begin(0);
    }

    pub(super) fn diagram_begin(&mut self, height: u16) {
        if let Some(copy) = &mut self.diagrams.copying {
            use tokio::sync::oneshot::error::TryRecvError;
            match copy.try_recv() {
                Err(TryRecvError::Empty) => {}
                result => {
                    self.diagrams.copying = None;
                    match result {
                        Ok(Ok(())) => self.confirmation("Diagram image copied"),
                        Ok(Err(err)) => self.failure(format!("Diagram copy failed · {err}")),
                        Err(_) => self.failure("Diagram copy interrupted"),
                    }
                }
            }
        }
        self.diagrams.pictures.clear();
        self.diagrams.rasters.begin_frame();
        self.diagrams.visible.clear();
        self.diagrams.settle_at = self.diagrams.settle_at.filter(|t| *t > Instant::now());
        MARKS.with_borrow_mut(Vec::clear);
        BUTTONS.with_borrow_mut(Vec::clear);
        self.diagrams.actions.clear();
        let graphics = if self.diagrams.capture {
            Some("Graphics (snapshot)".into())
        } else {
            self.diagrams.kind.map(|p| format!("{p:?}"))
        };
        let dark = !matches!(self.lua.registries.themes.lock().unwrap().base_color("bg"),Some(Color::Rgb(r,g,b)) if u16::from(r)+u16::from(g)+u16::from(b)>450);
        let mut cache = self.lua.diagrams.lock().unwrap();
        cache.cells = self.diagrams.cells;
        // Leave space for surrounding text, the action row and the composer.
        let limit = (height.saturating_mul(2) / 3).clamp(3, MAX_INLINE_ROWS);
        let resized = height != 0 && cache.row_limit != limit;
        if resized {
            cache.row_limit = limit;
        }
        let old = cache.caps;
        cache.update(graphics);
        let changed = cache.changed()
            || (resized || cache.dark != dark || old != cache.caps)
                && !cache.results.lock().unwrap().entries.is_empty();
        cache.dark = dark;
        drop(cache);
        if changed {
            self.lua.refresh_diagrams();
        }
    }

    pub(super) fn draw_diagrams(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        if !self.snapshot.approval.batch.is_empty()
            || self.question_open()
            || self.lua_overlay_open()
            || self.native_overlay_open()
            || self.surface.inspection.is_some()
        {
            self.diagrams.viewer = None;
            return;
        }
        if let Some(mut viewer) = self.diagrams.viewer.take() {
            self.diagrams.settle_at = None;
            viewer.draw(self, frame, area);
            self.diagrams.viewer = Some(viewer);
            return;
        }
        let top = self
            .surface
            .transcript_scroll
            .map_or(0, |(offset, total, rows)| {
                total.saturating_sub(rows).saturating_sub(offset)
            });
        self.diagrams.actions = BUTTONS.with_borrow_mut(std::mem::take);
        let mut marks = MARKS.with_borrow_mut(std::mem::take);
        // A late pixel pass must leave notifications and other windows intact.
        marks.retain(|m| !self.windows_cover(m.area));
        self.diagrams.viewport(top, Instant::now());
        if marks.is_empty() {
            self.diagrams.settle_at = None;
        }
        let mut marks = marks.into_iter().peekable();
        while let Some(m) = marks.next() {
            let mut visible = m.area;
            while marks
                .next_if(|n| {
                    n.key == m.key
                        && n.total == m.total
                        && n.row == m.row + visible.height
                        && n.area.y == visible.bottom()
                        && n.area.x == visible.x
                })
                .is_some()
            {
                visible.height += 1;
            }
            let Some(Preview::Picture(pic)) = self
                .lua
                .diagrams
                .lock()
                .unwrap()
                .results
                .lock()
                .unwrap()
                .entries
                .get(&m.key)
                .cloned()
            else {
                continue;
            };
            let mut full = visible;
            full.height = m.total;
            self.diagrams
                .paint(frame, &m.key, pic, full, m.row, visible.height, 100, (0, 0));
        }
    }
}

impl Surface {
    // Passthrough can be dropped while a pane is hidden. A new client
    // after reattach also has none of the previous terminal's image IDs.
    pub(super) fn refresh_images(&mut self, screen_replaced: bool) {
        self.presented.clear();
        if self.via_tmux || screen_replaced {
            self.rasters.clear();
        }
    }

    pub(super) fn ready(&self) -> Arc<tokio::sync::Notify> {
        self.rasters.ready.clone()
    }

    // These protocols require a fresh transfer for each crop. Keep the
    // layout fixed throughout a scroll burst and paint only its final crop.
    fn viewport(&mut self, top: u64, now: Instant) {
        self.settle_at = self.settle_at.filter(|t| *t > now);
        if self.viewport_top.replace(top).is_some_and(|old| old != top)
            && matches!(self.kind, Some(ProtocolType::Iterm2 | ProtocolType::Sixel))
        {
            self.settle_at = Some(now + Duration::from_millis(115));
        }
    }

    // Skip only the image cells in the ordinary text diff. The next frame
    // automatically clears cells no longer covered, because skip changed.
    pub(super) fn reserve(&self, frame: &mut ratatui::Frame) {
        let buf = frame.buffer_mut();
        for p in &self.visible {
            if buf.area.intersection(p.area) != p.area {
                continue;
            }
            for pos in p.area.positions() {
                buf[pos].set_skip(true);
            }
        }
    }

    // Never put an encoded bitmap in a cell. Ratatui measures both the old
    // and new symbol widths, even when a cell has not changed.
    pub(super) fn present(
        &mut self,
        out: &mut impl std::io::Write,
        bounds: Rect,
    ) -> std::io::Result<()> {
        self.visible
            .retain(|p| bounds.intersection(p.area) == p.area);
        let mut changed = false;
        for p in &self.visible {
            if self.presented.iter().any(|prev| p.same(prev)) {
                continue;
            }
            if !changed {
                out.write_all(b"\x1b7")?;
                changed = true;
            }
            p.draw(out)?;
        }
        if changed {
            out.write_all(b"\x1b8")?;
            out.flush()?;
        }
        self.presented.clone_from(&self.visible);
        Ok(())
    }

    pub(super) fn capture(&mut self) {
        self.capture = true;
    }
    pub(super) fn snapshot(&self, svg: &mut String) {
        use base64::{Engine, engine::general_purpose::STANDARD};
        for (area, img) in &self.pictures {
            let mut png = std::io::Cursor::new(Vec::new());
            if img.write_to(&mut png, image::ImageFormat::Png).is_ok() {
                let at = svg.rfind("</svg>").unwrap_or(svg.len());
                svg.insert_str(at,&format!(r#"<image xmlns:xlink="http://www.w3.org/1999/xlink" x="{}" y="{}" width="{}" height="{}" xlink:href="data:image/png;base64,{}"/>"#,u32::from(area.x)*9,u32::from(area.y)*19,u32::from(area.width)*9,u32::from(area.height)*19,STANDARD.encode(png.into_inner())));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        frame: &mut ratatui::Frame,
        key: &str,
        img: Arc<DynamicImage>,
        area: Rect,
        skip: u16,
        rows: u16,
        zoom: u32,
        pan: (u32, u32),
    ) {
        let (cw, ch) = self.cells.unwrap_or((9, 19));
        let (w, h) = (
            u32::from(area.width) * u32::from(cw),
            u32::from(area.height) * u32::from(ch),
        );
        if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 16_000_000 {
            return;
        }
        let scale = (w as f64 / img.width() as f64).min(h as f64 / img.height() as f64)
            * zoom as f64
            / 100.;
        let source_w = (w as f64 / scale).round().max(1.) as u32;
        let source_h = (h as f64 / scale).round().max(1.) as u32;
        let sx = pan.0.min(img.width().saturating_sub(source_w));
        let sy = pan.1.min(img.height().saturating_sub(source_h));
        let pw = img.width().min(source_w);
        let ph = img.height().min(source_h);
        let cols = (pw as f64 * scale / cw as f64)
            .round()
            .clamp(1., area.width as f64) as u16;
        let total = (ph as f64 * scale / ch as f64)
            .round()
            .clamp(1., area.height as f64) as u16;
        let top = (area.height - total) / 2;
        let first = skip.saturating_sub(top);
        let end = (skip + rows).saturating_sub(top).min(total);
        if end <= first {
            return;
        }
        let dest = Rect::new(
            area.x + (area.width - cols) / 2,
            area.y + top.saturating_sub(skip),
            cols,
            end - first,
        );
        self.actions.push((
            dest,
            key.split('-').next().unwrap_or_default().to_owned(),
            'v',
        ));
        let y = sy + ph * u32::from(first) / u32::from(total);
        let height = (ph * u32::from(end) / u32::from(total) + sy - y).max(1);
        if self.capture {
            self.pictures
                .push((dest, Arc::new(img.crop_imm(sx, y, pw, height))));
            return;
        }
        let Some(kind) = self.kind else { return };
        let kitty = kind == ProtocolType::Kitty;
        // Kitty can reuse all rows of the same virtual placement, even
        // when only one row of it is visible.
        let raster = Raster {
            key: key.into(),
            source: if kitty {
                (sx, sy, pw, ph)
            } else {
                (sx, y, pw, height)
            },
            cells: (cw, ch),
            size: (cols, if kitty { total } else { dest.height }),
        };
        let moving = !kitty && self.settle_at.is_some();
        if !moving && let Some(image) = self.rasters.get(raster, img, kind, self.via_tmux) {
            self.visible.push(Placement {
                image,
                area: dest,
                first,
            });
        } else if dest.width >= 12 {
            let middle = Rect::new(dest.x, dest.y + dest.height / 2, dest.width, 1);
            frame.render_widget(
                Paragraph::new("· diagram ·")
                    .centered()
                    .style(Style::default().add_modifier(Modifier::DIM)),
                middle,
            );
        }
    }
}

mod viewer;
use viewer::Viewer;

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn transcript_copy_uses_the_original_image_of_the_clicked_diagram() {
        use crate::runtime::tests::{FakeClipboard, make_runtime};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

        let (_dir, mut rt, _rx) = make_runtime().await;
        let clipboard = Arc::new(FakeClipboard::default());
        rt.clipboard_images = clipboard.clone();
        rt.diagrams.capture();
        rt.diagram_begin(40);
        let source = "flowchart LR\n A --> B";
        let other = "flowchart LR\n B --> C";
        rt.snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::assistant_text(format!(
            "```mermaid\n{source}\n```\n\n```mermaid\n{other}\n```"
        ))];
        let first = handle("mermaid", source);
        {
            let cache = rt.lua.diagrams.lock().unwrap();
            let format = if cache.dark { "dark" } else { "png" };
            for (id, width) in [(first.clone(), 501), (handle("mermaid", other), 612)] {
                cache.results.lock().unwrap().finish(
                    format!("{id}-{format}"),
                    Preview::Picture(Arc::new(DynamicImage::new_rgba8(width, 73))),
                );
            }
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
        let (button, _, _) = rt
            .diagrams
            .actions
            .iter()
            .find(|(_, id, verb)| id == &first && *verb == 'c')
            .unwrap();
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: button.x,
            row: button.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(rt.handle_mouse(click).await.unwrap());
        let ready = rt.lua.diagrams.lock().unwrap().ready.clone();
        ready.notified().await;
        terminal.draw(|f| rt.draw(f).unwrap()).unwrap();
        assert!(rt.diagrams.copying.is_none());
        assert!(!rt.diagrams_open());
        let copied = clipboard.image.lock().unwrap().take().unwrap();
        assert_eq!(copied.media_type, "image/png");
        let png =
            image::load_from_memory_with_format(&copied.data, image::ImageFormat::Png).unwrap();
        assert_eq!((png.width(), png.height()), (501, 73));
    }

    #[test]
    fn uncovering_an_image_clears_every_reserved_cell() {
        let area = Rect::new(0, 0, 8, 2);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(8, 2)).unwrap();
        let mut surface = Surface::default();
        surface.visible.push(Placement {
            area,
            first: 0,
            image: Arc::new(raster::Encoded::Inline("image".into())),
        });
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new("old text\nold text"), area))
            .unwrap();
        terminal.draw(|frame| surface.reserve(frame)).unwrap();
        let mut output = vec![];
        surface.present(&mut output, area).unwrap();
        assert!(!output.is_empty());
        assert_eq!(terminal.backend().buffer()[(0, 0)].symbol(), "o");
        surface.visible.clear();
        terminal.draw(|frame| surface.reserve(frame)).unwrap();
        surface.present(&mut output, area).unwrap();
        assert!(surface.presented.is_empty());
        assert_eq!(
            terminal.backend().buffer(),
            &ratatui::buffer::Buffer::empty(area)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn scroll_a_graphic_through_the_viewport() {
        let img = Arc::new(DynamicImage::ImageRgb8(image::RgbImage::from_fn(
            1200,
            700,
            |x, y| image::Rgb([(x / 31) as u8, (y / 17) as u8, ((x + y) / 21) as u8]),
        )));
        for (kind, via_tmux) in [
            (ProtocolType::Kitty, false),
            (ProtocolType::Kitty, true),
            (ProtocolType::Iterm2, false),
            (ProtocolType::Sixel, false),
        ] {
            let mut surface = Surface {
                kind: Some(kind),
                via_tmux,
                ..Default::default()
            };
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 46)).unwrap();
            let mut output = Vec::new();
            let mut draw = |surface: &mut Surface, step: u16, output: &mut Vec<u8>| {
                let skip = step.saturating_sub(10);
                let area = Rect::new(1, 10u16.saturating_sub(step), 104, 30);
                surface.visible.clear();
                let bounds = terminal
                    .draw(|frame| {
                        surface.paint(
                            frame,
                            "graphic",
                            img.clone(),
                            area,
                            skip,
                            30 - skip,
                            100,
                            (0, 0),
                        );
                        surface.reserve(frame);
                    })
                    .unwrap()
                    .area;
                output.clear();
                surface.present(output, bounds).unwrap();
            };
            let now = tokio::time::Instant::now().into_std();
            surface.viewport(0, now);
            draw(&mut surface, 0, &mut output);
            assert!(output.is_empty());
            surface.ready().notified().await;
            draw(&mut surface, 0, &mut output);
            assert!(!output.is_empty());
            if kind == ProtocolType::Kitty {
                let first = std::str::from_utf8(&output).unwrap();
                assert!(first.contains("a=T,U=1,f=100,c=104,r=29"));
                assert_eq!(first.contains("Ptmux;"), via_tmux);
            }
            for step in 0..24u16 {
                surface.viewport(
                    step.into(),
                    now + Duration::from_millis(u64::from(step) * 10),
                );
                draw(&mut surface, step, &mut output);
                if step == 0 || kind != ProtocolType::Kitty {
                    assert!(output.is_empty());
                } else {
                    let moves = std::str::from_utf8(&output).unwrap();
                    assert!(!moves.contains("_G"));
                    assert_eq!(
                        moves.matches('\u{10eeee}').count(),
                        104 * usize::from(29 - step.saturating_sub(10))
                    );
                    if step == 11 {
                        assert!(moves.contains("\u{10eeee}\u{30d}\u{305}"));
                    }
                }
            }
            if kind != ProtocolType::Kitty {
                let due = surface.settle_at.unwrap();
                surface.viewport(23, due);
                draw(&mut surface, 23, &mut output);
                surface.ready().notified().await;
                draw(&mut surface, 23, &mut output);
                assert!(!output.is_empty(), "the final crop is painted");
                draw(&mut surface, 23, &mut output);
                assert!(output.is_empty(), "idle frames do not upload the image");
            }
        }
    }

    #[test]
    fn blocked_passthrough_reaches_health_and_turn_but_text_modes_are_quiet() {
        let mut cache = Cache {
            tmux: Some(tmux::Client::Blocked),
            ..Default::default()
        };
        cache.update(None);
        assert!(cache.caps.tmux_blocked);
        assert!(!cache.caps.scenes());
        assert!(
            cache
                .health()
                .iter()
                .any(|s| s.contains("tmux set -p allow-passthrough on"))
        );
        cache.configure(serde_json::json!({"display":"source"}));
        cache.update(None);
        assert!(!cache.caps.tmux_blocked);
    }

    #[test]
    fn old_previews_yield_space_to_new_ones() {
        let mut results = Results::default();
        for i in 0..33 {
            results.finish(i.to_string(), Preview::Text("abc".into()));
        }
        assert!(matches!(results.entries["0"], Preview::Evicted));
        assert!(matches!(results.entries["32"], Preview::Text(_)));
        assert_eq!(results.bytes, 96);
    }

    #[test]
    fn only_direct_terminals_use_the_inner_environment() {
        assert_eq!(protocol("auto", "xterm-256color", ""), None);
        assert_eq!(
            protocol("auto", "xterm-kitty", ""),
            Some(ProtocolType::Kitty)
        );
        assert_eq!(protocol("auto", "tmux-256color", "WezTerm"), None);
        assert_eq!(protocol("auto", "screen", "iTerm.app"), None);
        assert_eq!(
            protocol("auto", "xterm-256color", "iTerm.app"),
            Some(ProtocolType::Iterm2)
        );
        assert_eq!(
            protocol("sixel", "xterm-256color", ""),
            Some(ProtocolType::Sixel)
        );
    }
    #[test]
    fn text_and_source_overrides_win_over_graphics() {
        let mut cache = Cache::default();
        cache.update(Some("Kitty".into()));
        assert!(cache.caps.scenes());
        cache.configure(serde_json::json!({"display":"ascii","review":false}));
        cache.update(Some("Kitty".into()));
        assert_eq!(cache.caps.display, Display::Ascii);
        assert!(!cache.caps.scenes());
        assert!(!cache.caps.review);
        assert!(matches!(
            cache.get("excalidraw", "{}"),
            Some((_, Preview::Failed(_)))
        ));
        cache.configure(serde_json::json!({"display":"source"}));
        cache.update(Some("Kitty".into()));
        assert!(cache.get("mermaid", "flowchart LR").is_none());
        assert!(cache.get("excalidraw", "{}").is_none());
    }
}
