//! Diagram layout is cached by Markdown like other blocks. The helper
//! renders off the UI thread. Only this final paint pass speaks graphics.
use super::*;
use image::{DynamicImage, imageops::FilterType};
use ratatui::{
    style::{Color, Modifier, Style},
    widgets::{Clear, Paragraph},
};
use ratatui_image::{
    Image,
    picker::ProtocolType,
    protocol::{Protocol, iterm2::Iterm2, kitty::Kitty, sixel::Sixel},
};
use rb_schema::diagrams::{Diagrams, Display};
use sha2::{Digest, Sha256};
use std::io::IsTerminal;
use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex},
};

mod tmux;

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

type ProtocolId = (String, Rect, u32, u32, u32);

enum Encoded {
    Direct(Protocol),
    Tmux(tmux::Picture),
}

impl Encoded {
    fn render(&self, frame: &mut ratatui::Frame, area: Rect) {
        match self {
            Self::Direct(protocol) => frame.render_widget(Image::new(protocol), area),
            Self::Tmux(picture) => frame.render_widget(picture, area),
        }
    }
}

#[derive(Default)]
pub(super) struct Surface {
    kind: Option<ProtocolType>,
    cells: Option<(u16, u16)>,
    via_tmux: bool,
    capture: bool,
    pictures: Vec<(Rect, Arc<DynamicImage>)>,
    protocols: HashMap<ProtocolId, Encoded>,
    deferred: Option<Vec<ProtocolId>>,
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
        self.diagrams.pictures.clear();
        if let Some(ids) = &mut self.diagrams.deferred {
            ids.clear();
        }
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
            viewer.draw(self, frame, area);
            self.diagrams.viewer = Some(viewer);
            return;
        }
        self.diagrams.actions = BUTTONS.with_borrow_mut(std::mem::take);
        let marks = MARKS.with_borrow_mut(std::mem::take);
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
    pub(super) fn refresh_tmux_images(&mut self) -> bool {
        if !self.via_tmux || self.protocols.is_empty() {
            return false;
        }
        self.protocols.clear();
        true
    }

    // The harness can draw many times into its TestBackend before it
    // presents a frame. Kitty transmits a picture only on the first draw.
    pub(super) fn defer_protocols(&mut self) {
        self.deferred = Some(Vec::new());
    }
    pub(super) fn present(&self, frame: &mut ratatui::Frame) {
        for id in self.deferred.iter().flatten() {
            if let Some(protocol) = self.protocols.get(id)
                && frame.area().intersection(id.1) == id.1
            {
                protocol.render(frame, id.1);
            }
        }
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
        let id = (key.to_owned(), dest, sx, y, zoom);
        if self.capture || !self.protocols.contains_key(&id) {
            let crop = img.crop_imm(sx, y, pw, height);
            if self.capture {
                self.pictures.push((dest, Arc::new(crop)));
                return;
            }
            let Some(kind) = self.kind else { return };
            let pixels = crop.resize_exact(
                u32::from(cols) * u32::from(cw),
                u32::from(dest.height) * u32::from(ch),
                FilterType::Triangle,
            );
            // Picker::from_fontsize silently runs tmux set-option. Construct
            // the exact-size protocol directly, including for direct terminals.
            let proto = if self.via_tmux {
                tmux::Picture::new(pixels, dest).ok().map(Encoded::Tmux)
            } else {
                match kind {
                    ProtocolType::Kitty => {
                        let id = (uuid::Uuid::new_v4().as_u128() as u32).max(1);
                        Kitty::new(pixels, dest, id, false).map(Protocol::Kitty)
                    }
                    ProtocolType::Sixel => Sixel::new(pixels, dest, false).map(Protocol::Sixel),
                    ProtocolType::Iterm2 => Iterm2::new(pixels, dest, false).map(Protocol::ITerm2),
                    ProtocolType::Halfblocks => return,
                }
                .ok()
                .map(Encoded::Direct)
            };
            if let Some(proto) = proto {
                if self.protocols.len() >= 8 {
                    self.protocols.clear();
                }
                self.protocols.insert(id.clone(), proto);
            }
        }
        if let Some(ids) = &mut self.deferred {
            ids.push(id);
        } else if let Some(protocol) = self.protocols.get(&id) {
            protocol.render(frame, dest);
        }
    }
}

mod viewer;
use viewer::Viewer;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tmux_uses_quiet_bounded_transfers_and_plain_placeholders() {
        let area = Rect::new(0, 0, 12, 6);
        let pixels = DynamicImage::new_rgb8(120, 114);
        let proto = Encoded::Tmux(tmux::Picture::new(pixels, area).unwrap());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(12, 6)).unwrap();
        terminal.draw(|frame| proto.render(frame, area)).unwrap();
        let first = terminal.backend().buffer()[(0, 0)].symbol();
        assert!(first.starts_with("\x1bPtmux;\x1b\x1b_Gq=2,"));
        terminal.draw(|frame| proto.render(frame, area)).unwrap();
        for y in 0..6 {
            let row = terminal.backend().buffer()[(0, y)].symbol();
            assert!(!row.contains("_G"));
            assert_eq!(row.matches('\u{10eeee}').count(), 12);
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
