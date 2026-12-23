//! The list and preview share one selection, including actions from the transcript.
use super::*;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

#[derive(Clone, Copy)]
enum Target {
    Item(usize),
    Key(KeyCode),
}

struct Entry {
    caption: String,
    message: String,
    index: usize,
    lang: String,
    source: String,
}
impl Entry {
    fn name(&self) -> &'static str {
        if self.lang == "mermaid" {
            "Mermaid"
        } else {
            "Excalidraw"
        }
    }
}

pub(super) struct Viewer {
    hits: Vec<(Rect, Target)>,
    list: bool,
    direct_save: bool,
    items: Vec<Entry>,
    at: usize,
    zoom: u32,
    pan: (u32, u32),
    source: bool,
    path: Option<String>,
    status: String,
}

impl TuiRuntime {
    pub(in crate::runtime) fn diagram_caps(&self) -> Diagrams {
        self.lua.diagrams.lock().unwrap().caps
    }
    pub(in crate::runtime) fn diagrams_open(&self) -> bool {
        self.diagrams.viewer.is_some()
    }
    pub(in crate::runtime) fn diagram_paste(&mut self, text: &str) {
        if let Some(path) = self.diagrams.viewer.as_mut().and_then(|v| v.path.as_mut()) {
            let text = super::paste::single_line_paste(text);
            if path.len() + text.len() <= 2048 {
                path.push_str(&text);
            }
        }
    }
    pub(in crate::runtime) fn open_diagrams(&mut self) {
        self.open_diagram_at(None, 'v');
    }
    fn open_diagram_at(&mut self, handle_id: Option<&str>, action: char) {
        let caps = self.diagram_caps();
        let mut items = Vec::new();
        for msg in &self.snapshot.displayed_transcript().messages {
            let text = clipboard::extract_message_text(msg);
            let mut remaining = text.as_str();
            for (index, (lang, source)) in rb_diagrams::fences(&text).into_iter().enumerate() {
                if (lang == "mermaid" && caps.mermaid) || (lang == "excalidraw" && caps.excalidraw)
                {
                    let before = if let Some((before, after)) = remaining.split_once(&source) {
                        remaining = after;
                        before
                    } else {
                        remaining
                    };
                    let lead = before
                        .lines()
                        .rev()
                        .map(str::trim)
                        .find(|line| {
                            !line.is_empty() && !line.contains("```") && !line.contains("~~~")
                        })
                        .unwrap_or_default();
                    let label = source
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("title "))
                        .filter(|_| lang == "mermaid")
                        .or_else(|| {
                            lead.split_once("**")
                                .and_then(|(_, tail)| tail.split_once("**").map(|(label, _)| label))
                        })
                        .unwrap_or(lead);
                    let caption = label
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(120)
                        .collect();
                    items.push(Entry {
                        caption,
                        message: msg.id.clone(),
                        index,
                        lang,
                        source,
                    });
                }
            }
        }
        if items.is_empty() {
            self.notice("No enabled diagrams in the loaded conversation.");
            return;
        }
        let at = if let Some(id) = handle_id {
            let Some(at) = items
                .iter()
                .rposition(|entry| handle(&entry.lang, &entry.source) == id)
            else {
                self.warning("Wait for the diagram to finish before opening it.");
                return;
            };
            at
        } else {
            items.len() - 1
        };
        self.diagrams.viewer = Some(Viewer {
            at,
            hits: Vec::new(),
            list: items.len() > 1,
            direct_save: action == 'e',
            items,
            zoom: 100,
            pan: (0, 0),
            source: false,
            path: (action == 'e').then(String::new),
            status: String::new(),
        });
    }

    // The full preview is independent of the visible crop and terminal cell
    // size. Text terminals and evicted previews can render the same PNG on demand.
    fn copy_diagram_image(&mut self, id: &str) {
        if self.diagrams.copying.is_some() {
            self.notice("A diagram is still being copied.");
            return;
        }
        let cache = self.lua.diagrams.lock().unwrap();
        let format = if cache.dark { "dark" } else { "png" };
        let key = format!("{id}-{format}");
        let preview = cache.results.lock().unwrap().entries.get(&key).cloned();
        let ready = cache.ready.clone();
        drop(cache);
        // A finished fence can already be visible while its message streams.
        // Only look for source when a full-size bitmap isn't already available.
        let source = if matches!(preview, Some(Preview::Picture(_))) {
            None
        } else {
            let transcript = self.snapshot.displayed_transcript();
            let find = |text: &str| {
                rb_diagrams::fences(text)
                    .into_iter()
                    .find(|(lang, src)| handle(lang, src) == id)
            };
            find(&transcript.streaming.text).or_else(|| {
                transcript
                    .messages
                    .iter()
                    .rev()
                    .find_map(|msg| find(&clipboard::extract_message_text(msg)))
            })
        };
        let clipboard = self.clipboard_images.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        self.diagrams.copying = Some(receive);
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<()> {
                let png = if let Some(Preview::Picture(image)) = preview {
                    let mut bytes = std::io::Cursor::new(Vec::new());
                    image.write_to(&mut bytes, image::ImageFormat::Png)?;
                    bytes.into_inner()
                } else if let Some((lang, source)) = source {
                    rb_diagrams::convert(&lang, &source, format)?
                } else {
                    anyhow::bail!("Diagram unavailable. Wait for the message to finish.")
                };
                clipboard.write_png(&png)
            })
            .await
            .unwrap_or_else(|_| Err(anyhow!("Image copy interrupted")));
            let _ = send.send(result);
            ready.notify_one();
        });
    }

    pub(in crate::runtime) async fn diagram_mouse(&mut self, mouse: MouseEvent) -> Result<bool> {
        if !mouse.modifiers.is_empty() {
            return Ok(false);
        }
        let pos = Position::new(mouse.column, mouse.row);
        let click = mouse.kind == MouseEventKind::Down(MouseButton::Left);
        if let Some(view) = self.diagrams.viewer.as_mut() {
            let target = match mouse.kind {
                MouseEventKind::ScrollUp if view.path.is_none() => {
                    Some(Target::Item(view.at.saturating_sub(1)))
                }
                MouseEventKind::ScrollDown if view.path.is_none() => {
                    Some(Target::Item((view.at + 1).min(view.items.len() - 1)))
                }
                _ if click => view
                    .hits
                    .iter()
                    .find(|(r, _)| r.contains(pos))
                    .map(|(_, t)| *t),
                _ => None,
            };
            match target {
                Some(Target::Item(i)) => view.select(i),
                Some(Target::Key(key)) => {
                    self.diagram_key(KeyEvent::new(key, KeyModifiers::NONE))
                        .await?;
                }
                None => return Ok(false),
            }
            return Ok(true);
        }
        if click
            && self
                .surface
                .transcript_mouse_area
                .is_some_and(|r| r.contains(pos))
            && let Some((_, id, action)) = self
                .diagrams
                .actions
                .iter()
                .rev()
                .find(|(rect, _, _)| rect.contains(pos))
                .cloned()
        {
            if action == 'c' {
                self.copy_diagram_image(&id);
            } else {
                self.open_diagram_at(Some(&id), action);
            }
            return Ok(true);
        }
        Ok(false)
    }
    pub(in crate::runtime) async fn diagram_key(&mut self, key: KeyEvent) -> Result<LoopControl> {
        use KeyCode::*;
        let Some(mut view) = self.diagrams.viewer.take() else {
            return Ok(LoopControl::Continue);
        };
        let entry = &view.items[view.at];
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c') {
            return Ok(LoopControl::Continue);
        }
        if let Some(path) = &mut view.path {
            match key.code {
                Esc if view.direct_save => return Ok(LoopControl::Continue),
                Esc => view.path = None,
                Backspace => {
                    path.pop();
                }
                Enter if !path.trim().is_empty() => {
                    if let Some(session_id) = self.snapshot.input_session_id().map(str::to_owned) {
                        self.client
                            .send(ClientRequest::ExportDiagram {
                                session_id,
                                message_id: entry.message.clone(),
                                index: entry.index,
                                path: path.trim().to_owned(),
                            })
                            .await?;
                    }
                    return Ok(LoopControl::Continue);
                }
                Char(c) if !c.is_control() && path.len() < 2048 => path.push(c),
                _ => {}
            }
        } else {
            view.status.clear();
            match key.code {
                Esc | Char('q') => return Ok(LoopControl::Continue),
                Char('e') => view.path = Some(String::new()),
                Char('c') => {
                    let copy = self.lua.registries.clipboard.lock().unwrap().clone();
                    view.status = if (copy.0)(&entry.source) {
                        "Source copied"
                    } else {
                        "Clipboard unavailable"
                    }
                    .into();
                }
                Char('s') => {
                    view.source = !view.source;
                    view.pan = (0, 0);
                }
                Tab if view.items.len() > 1 => view.list = !view.list,
                Home => view.select(0),
                End => view.select(view.items.len() - 1),
                Up | Char('k') if view.list && view.zoom == 100 && !view.source => {
                    view.select(view.at.saturating_sub(1))
                }
                Down | Char('j') if view.list && view.zoom == 100 && !view.source => {
                    view.select((view.at + 1).min(view.items.len() - 1))
                }
                Char('[' | ']') => {
                    let n = view.items.len();
                    view.select((view.at + if key.code == Char(']') { 1 } else { n - 1 }) % n);
                }
                Char('+' | '=') => view.zoom = (view.zoom + 25).min(400),
                Char('-') => view.zoom = view.zoom.saturating_sub(25).max(100),
                Char('0') => {
                    view.pan = (0, 0);
                    view.zoom = 100;
                }
                Left | Char('h') => view.pan.0 = view.pan.0.saturating_sub(5),
                Right | Char('l') => view.pan.0 = (view.pan.0 + 5).min(10000),
                Up | Char('k') => view.pan.1 = view.pan.1.saturating_sub(1),
                Down | Char('j') => view.pan.1 = (view.pan.1 + 1).min(10000),
                _ => {}
            }
        }
        self.diagrams.viewer = Some(view);
        Ok(LoopControl::Continue)
    }
}

impl Viewer {
    fn select(&mut self, index: usize) {
        self.at = index;
        self.zoom = 100;
        self.pan = (0, 0);
        self.status.clear();
    }

    pub(super) fn draw(&mut self, rt: &mut TuiRuntime, frame: &mut ratatui::Frame, area: Rect) {
        use ratatui::layout::Margin;
        let entry = &self.items[self.at];
        let mut cache = rt.lua.diagrams.lock().unwrap();
        let dark = cache.dark;
        let muted = if dark {
            Color::Rgb(157, 170, 193)
        } else {
            Color::Rgb(76, 92, 115)
        };
        let accent = if dark {
            Color::Rgb(106, 213, 219)
        } else {
            Color::Rgb(0, 103, 125)
        };
        let base = Style::default()
            .bg(if dark {
                Color::Rgb(24, 28, 38)
            } else {
                Color::Rgb(246, 248, 250)
            })
            .fg(if dark {
                Color::Rgb(225, 231, 239)
            } else {
                Color::Rgb(30, 41, 57)
            });
        frame.render_widget(Clear, area);
        frame.buffer_mut().set_style(area, base);
        self.hits.clear();
        if area.width < 10 || area.height < 6 {
            return;
        }
        let selected = base.bg(if dark {
            Color::Rgb(38, 58, 73)
        } else {
            Color::Rgb(213, 234, 244)
        });
        let mut inner = area.inner(Margin {
            horizontal: 3,
            vertical: 2,
        });
        let row = |x, y, w| Rect::new(x, y, w, 1);
        let title = entry.name();
        let heading = base.fg(accent).add_modifier(Modifier::BOLD);
        if let Some(path) = &self.path {
            let w = inner.width.min(74);
            let h = area.height.min(11);
            let popup = Rect::new(
                area.x + (area.width - w) / 2,
                area.y + (area.height - h) / 2,
                w,
                h,
            );
            let x = popup.x + 2;
            let y = popup.y;
            let line = |offset| row(x, y + offset, w.saturating_sub(4));
            let ext = if entry.lang == "mermaid" {
                "mmd"
            } else {
                "excalidraw"
            };
            frame.render_widget(
                ratatui::widgets::Block::bordered()
                    .style(selected)
                    .border_style(base.fg(accent)),
                popup,
            );
            frame.render_widget(
                Paragraph::new(format!(
                    "Export {title}   ·   {} / {}",
                    self.at + 1,
                    self.items.len()
                ))
                .style(selected.fg(accent).add_modifier(Modifier::BOLD)),
                line(1),
            );
            let show = crate::text::ellipsize_start(path, usize::from(w.saturating_sub(8)));
            frame.render_widget(Paragraph::new(format!(" {show}▏")).style(base), line(3));
            if h >= 10 {
                frame.render_widget(
                    Paragraph::new(format!(
                        "Type or paste a new path   .png   .svg   .jpg   .{ext}"
                    ))
                    .style(selected.fg(muted)),
                    line(5),
                );
                frame.render_widget(
                    Paragraph::new("Relative paths start in the session directory.")
                        .style(selected.fg(muted)),
                    line(6),
                );
                for (offset, label, code) in [
                    (0, "[ Save · Enter ]", KeyCode::Enter),
                    (19, "[ Cancel · Esc ]", KeyCode::Esc),
                ] {
                    if offset + 16 <= w.saturating_sub(4) {
                        let rect = row(x + offset, y + 8, 16);
                        frame.render_widget(Paragraph::new(label).style(selected.fg(accent)), rect);
                        self.hits.push((rect, Target::Key(code)));
                    }
                }
            }
            return;
        }
        let total = self.items.len();
        let list_visible = self.list && area.width >= 80 && area.height >= 12;
        let count = format!("Diagrams   {} / {total}", self.at + 1);
        frame.render_widget(
            Paragraph::new(count).style(heading),
            row(inner.x, area.y + 1, inner.width),
        );
        if list_visible {
            let w = (area.width / 4).clamp(24, 36);
            let page = usize::from((inner.height - 2) / 3);
            let first = self
                .at
                .saturating_sub(page / 2)
                .min(total.saturating_sub(page));
            for (offset, item) in self.items.iter().skip(first).take(page).enumerate() {
                let i = first + offset;
                let rect = Rect::new(inner.x, inner.y + 1 + offset as u16 * 3, w - 2, 2);
                let style = if i == self.at { selected } else { base };
                let current = if i == self.at { "▸" } else { " " };
                let caption = if item.caption.is_empty() {
                    format!("Diagram {}", i + 1)
                } else {
                    item.caption.clone()
                };
                let label = crate::text::ellipsize(&caption, usize::from(w - 5));
                let lines = vec![
                    ratatui::text::Line::styled(
                        format!("{current} {label}"),
                        if i == self.at {
                            style.fg(accent).add_modifier(Modifier::BOLD)
                        } else {
                            style
                        },
                    ),
                    ratatui::text::Line::styled(
                        format!("  {:02}  {}", i + 1, item.name()),
                        style.fg(muted),
                    ),
                ];
                frame.render_widget(Paragraph::new(lines).style(style), rect);
                self.hits.push((rect, Target::Item(i)));
            }
            frame.render_widget(
                ratatui::widgets::Block::default()
                    .borders(ratatui::widgets::Borders::RIGHT)
                    .border_style(selected.fg(muted)),
                Rect::new(inner.x, inner.y, w, inner.height),
            );
            inner.x += w + 2;
            inner.width -= w + 2;
        }
        let preview = (!self.source)
            .then(|| cache.preview(&entry.lang, &entry.source, true))
            .flatten();
        let mode = if self.source {
            "Source".into()
        } else if matches!(preview, Some((_, Preview::Picture(_)))) {
            format!("{}%", self.zoom)
        } else {
            cache.protocol.clone()
        };
        let title_x = if list_visible { inner.x } else { inner.x + 22 };
        let space = inner.right().saturating_sub(title_x);
        frame.render_widget(
            Paragraph::new(format!("{title}   ·   {mode}")).style(base.fg(muted)),
            row(title_x, area.y + 1, space),
        );
        if space >= 60 {
            for (dist, label, key) in [
                (
                    39,
                    if self.source {
                        "[ View ]"
                    } else {
                        "[ Source ]"
                    },
                    's',
                ),
                (27, "[ Copy source ]", 'c'),
                (10, "[ Export ]", 'e'),
            ] {
                let rect = row(inner.right() - dist, area.y + 1, label.len() as u16);
                frame.render_widget(Paragraph::new(label).style(heading), rect);
                self.hits.push((rect, Target::Key(KeyCode::Char(key))));
            }
        }
        let mut foot = if total > 1 {
            "[ ] Browse   Tab List   ".to_string()
        } else {
            String::new()
        };
        foot.push_str("s Source   c Copy source   e Export   + − Zoom   Arrows Pan   0 Fit");
        if !self.status.is_empty() {
            foot = self.status.clone();
        }
        let bottom = area.bottom() - 2;
        frame.render_widget(
            Paragraph::new(foot).style(base.fg(muted)),
            row(area.x + 3, bottom, area.width.saturating_sub(18)),
        );
        if area.width >= 20 {
            let close = row(area.right() - 14, bottom, 11);
            frame.render_widget(Paragraph::new("[ Esc × ]").style(base.fg(accent)), close);
            self.hits.push((close, Target::Key(KeyCode::Esc)));
        }
        let inner = inner.inner(Margin {
            horizontal: 0,
            vertical: 1,
        });
        match preview {
            Some((key, Preview::Picture(img))) => {
                self.pan.0 = self.pan.0.min(100);
                self.pan.1 = self.pan.1.min(25);
                let pan = (
                    self.pan.0 * img.width() / 100,
                    self.pan.1 * img.height() / 25,
                );
                rt.diagrams
                    .paint(frame, &key, img, inner, 0, inner.height, self.zoom, pan);
            }
            other => {
                let text = match other {
                    Some((_, Preview::Text(text))) => text,
                    Some((_, Preview::Loading)) => "Rendering…".into(),
                    Some((_, Preview::Failed(e))) => format!("{e}\n\n{}", entry.source),
                    _ => entry.source.clone(),
                };
                let text: String = text
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
                let mut para = Paragraph::new(text).style(base);
                if self.source || entry.lang == "excalidraw" {
                    para = para.wrap(ratatui::widgets::Wrap { trim: false })
                }
                frame.render_widget(para.scroll((self.pan.1 as u16, self.pan.0 as u16)), inner);
            }
        }
    }
}
