//! The TUI as `rb-harness` runs it: the runtime and Lua the user runs, on a
//! virtual screen, linked to a daemon the harness hosts. The harness drives
//! it with the verbs here (keys, text, size, theme) and reads it back
//! (`screen`, `state`, `snapshot`). Its frames can also go to a real
//! terminal ([`HarnessUi::show`]), whose keys come back in.
//!
//! The UI's clock is the real one: the daemon behind it runs on wall time.

use super::headless::{BUILD, HeadlessUi};
use super::lifecycle::open_session_request;
use crate::keymap::{KeyChord, canonical_char_key};
use crate::lua::{Bundle, UiPluginSources};
use anyhow::{Context, Result, anyhow};
use crossterm::event::KeyEvent;
use rb_client::link::DaemonLink;
use rb_ipc::ServerEvent;
use rb_ipc::ui_inspection::UiFrame;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Instant;

/// The build the UI says it is. A daemon that says the same raises no
/// mismatch notice.
pub const UI_BUILD: &str = BUILD;

/// The verbs [`HarnessUi::verb`] takes.
pub const UI_VERBS: &[&str] = &[
    "type", "key", "paste", "cmd", "resize", "theme", "screen", "state", "mouse",
];

/// The words after a verb: flags first, by name, then what is left in
/// order. A `--` ends the flags.
pub struct Words {
    words: Vec<String>,
    /// The caller's `@file` words and the text each names: the caller read
    /// them, where it is.
    files: std::collections::BTreeMap<String, String>,
}

impl Words {
    pub fn new(words: &[String], files: std::collections::BTreeMap<String, String>) -> Self {
        Self {
            words: words.to_vec(),
            files,
        }
    }

    /// Where flags may be: up to a `--`.
    fn flag_zone(&self) -> usize {
        self.words
            .iter()
            .position(|w| w == "--")
            .unwrap_or(self.words.len())
    }

    /// Whether the flag `name` is there, taking it out.
    pub fn flag(&mut self, name: &str) -> bool {
        match self.words[..self.flag_zone()]
            .iter()
            .position(|w| w == name)
        {
            Some(at) => {
                self.words.remove(at);
                true
            }
            None => false,
        }
    }

    /// The value of `name` (`--name value` or `--name=value`), taken out.
    pub fn value(&mut self, name: &str) -> Result<Option<String>> {
        let zone = self.flag_zone();
        let prefix = format!("{name}=");
        if let Some(at) = self.words[..zone]
            .iter()
            .position(|w| w.starts_with(&prefix))
        {
            return Ok(Some(self.words.remove(at)[prefix.len()..].to_string()));
        }
        match self.words[..zone].iter().position(|w| w == name) {
            Some(at) if at + 1 < zone => {
                self.words.remove(at);
                Ok(Some(self.words.remove(at)))
            }
            Some(_) => Err(anyhow!("{name} needs a value")),
            None => Ok(None),
        }
    }

    pub fn number<T: std::str::FromStr>(&mut self, name: &str) -> Result<Option<T>> {
        match self.value(name)? {
            Some(word) => word
                .parse()
                .map(Some)
                .map_err(|_| anyhow!("{name} takes a number, not {word:?}")),
            None => Ok(None),
        }
    }

    fn strip_marker(&mut self) {
        if let Some(at) = self.words.iter().position(|w| w == "--") {
            self.words.remove(at);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// The next word.
    pub fn positional(&mut self, missing: &str) -> Result<String> {
        self.strip_marker();
        anyhow::ensure!(!self.words.is_empty(), "{missing}");
        Ok(self.words.remove(0))
    }

    /// Every word left, as one text.
    pub fn text(&mut self, missing: &str) -> Result<String> {
        self.strip_marker();
        anyhow::ensure!(!self.words.is_empty(), "{missing}");
        Ok(std::mem::take(&mut self.words).join(" "))
    }

    /// Every word left, or the file `@path` names.
    pub fn content(&mut self, missing: &str) -> Result<String> {
        let text = self.text(missing)?;
        self.resolve(&text)
    }

    /// `text`, or the text of the file `@path` names, as the caller read it.
    pub fn resolve(&self, text: &str) -> Result<String> {
        match self.files.get(text) {
            Some(content) => Ok(content.clone()),
            None if is_file_word(text) => Err(anyhow!("no file {}", &text[1..])),
            None => Ok(text.to_string()),
        }
    }

    /// Fail when words are left over.
    pub fn done(&self) -> Result<()> {
        anyhow::ensure!(
            self.words.is_empty(),
            "more words than the verb takes: {}",
            self.words.join(" ")
        );
        Ok(())
    }
}

/// Whether `word` names a file: `@path`. Text with a line break or a second
/// `@` (an edit's `@@` marker diff) is text.
pub fn is_file_word(word: &str) -> bool {
    word.strip_prefix('@')
        .is_some_and(|path| !path.is_empty() && !path.starts_with('@') && !path.contains('\n'))
}

/// The UI the harness drives.
pub struct HarnessUi {
    ui: HeadlessUi,
    /// When the UI's clock last caught up with the wall.
    caught_up: Instant,
}

impl HarnessUi {
    /// Build the UI over `link`, a daemon's, and open a session on
    /// `provider` and `model` in `cwd`.
    pub async fn start(
        bundle: Bundle,
        config_dir: &Path,
        size: (u16, u16),
        link: Box<dyn DaemonLink>,
        provider: &str,
        model: &str,
        cwd: &Path,
    ) -> Result<Self> {
        let plugins = UiPluginSources {
            bundle,
            config_dir: config_dir.to_path_buf(),
        }
        .bundled();
        let mut ui = HeadlessUi::configured(
            plugins,
            bundle,
            config_dir.to_path_buf(),
            size,
            false,
            Some(link),
        )?;
        ui.start().await?;
        let mut open = open_session_request(
            None,
            provider.to_string(),
            model.to_string(),
            Vec::new(),
            Vec::new(),
            false,
            false,
        );
        if let rb_ipc::ClientRequest::OpenSession { cwd: at, .. } = &mut open {
            *at = cwd.to_string_lossy().into_owned();
        }
        ui.rt.client.send(open).await?;
        ui.rt.await_session_opened().await?;
        ui.rt.sync_ui_plugins()?;
        if std::env::var_os("RB_HARNESS_GRAPHICS").is_some() {
            ui.rt.diagrams.capture();
        } else {
            ui.rt.probe_graphics().await;
            if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                ui.rt.playback = Some(Default::default());
            }
        }
        ui.rt.diagram_begin(0);
        ui.rt.snapshot.connection = ui.rt.connected_view();
        ui.rt.announce_build_mismatch();
        ui.finish_effects().await?;
        Ok(Self {
            ui,
            caught_up: Instant::now(),
        })
    }

    pub fn session_id(&self) -> Option<String> {
        self.ui.rt.snapshot.session_id.clone()
    }

    /// The daemon's next event.
    pub async fn next_event(&self) -> Option<ServerEvent> {
        self.ui.rt.client.next_event().await
    }

    /// Hand `event` to the UI, as its loop would.
    pub async fn deliver(&mut self, event: ServerEvent) -> Result<()> {
        self.ui.receive(event).await
    }

    /// Hand every event the daemon has sent so far to the UI. How many
    /// there were.
    pub async fn pump(&mut self) -> Result<usize> {
        let mut n = 0;
        while let Some(event) = self.ui.rt.client.try_next_event().await {
            self.ui.receive(event).await?;
            n += 1;
        }
        Ok(n)
    }

    /// Match the terminal's Lua wakeups between ordinary harness ticks.
    /// The headless clock measures time since the last tick.
    pub fn next_tick(&self, heartbeat: std::time::Duration) -> Instant {
        let rt = &self.ui.rt;
        let delay = rt
            .lua_ui
            .next_wake()
            .map(|due| due.saturating_duration_since(rt.ui_now()))
            .unwrap_or(heartbeat)
            .clamp(std::time::Duration::from_millis(1), heartbeat);
        let tick = self.caught_up + delay;
        rt.playback
            .as_ref()
            .and_then(|p| p.next())
            .map(|due| self.caught_up + due.saturating_duration_since(rt.ui_now()))
            .into_iter()
            .chain(rt.diagrams.settle_at)
            .fold(tick, Instant::min)
    }

    /// Let the UI's clock catch up with the wall: spinners turn, toasts run
    /// out, countdowns count.
    pub async fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        let passed = now.saturating_duration_since(self.caught_up);
        self.caught_up = now;
        self.ui
            .advance(u64::try_from(passed.as_millis()).unwrap_or(u64::MAX))
            .await
    }

    /// A key as a terminal reported it. `true` when it asked the UI to quit.
    pub async fn press_event(&mut self, key: KeyEvent) -> Result<bool> {
        self.ui.press_event(key).await
    }

    pub fn mouse_wanted(&self) -> bool {
        self.ui.rt.mouse_wanted()
    }

    pub async fn mouse_event(&mut self, mouse: crossterm::event::MouseEvent) -> Result<()> {
        if self.ui.rt.handle_mouse(mouse).await? {
            self.ui.finish_effects().await?;
        }
        Ok(())
    }

    pub async fn paste(&mut self, text: &str) -> Result<()> {
        self.ui.paste(text).await
    }

    pub async fn resize(&mut self, width: u16, height: u16) -> Result<()> {
        self.ui.resize(width, height)?;
        self.ui.finish_effects().await
    }

    /// Type `text` into the input box and press Enter: the user's message.
    /// `true` when a key asked the UI to quit.
    pub async fn submit(&mut self, text: &str) -> Result<bool> {
        let mut keys = typed(text);
        keys.push(chord("enter"));
        self.press(&keys).await
    }

    /// Whether the UI shows the agent at work: a turn streams, waits or
    /// runs tools.
    pub fn busy(&self) -> bool {
        self.ui.rt.is_agent_running()
    }

    /// Whether a toast is on screen: the msg layer's toast stack, which
    /// claims the host's notices, or a native toast where nothing claims
    /// them. Reads the stack only if a UI loaded it: requiring it would
    /// register its views.
    pub fn toasts_up(&self) -> Result<bool> {
        const STACK: &str = r#"
            local stack = package.loaded["rb.ui.msg.views.toast"]
            return type(stack) == "table" and stack.count() or 0
        "#;
        let stacked = self.ui.rt.lua.eval_json(STACK)?.as_u64().unwrap_or(0);
        Ok(stacked > 0 || self.ui.rt.lua_ui.has_toasts())
    }

    /// Whether the UI waits on the user: a question or an approval card is
    /// up.
    pub fn waits_on_user(&self) -> bool {
        !self.ui.rt.snapshot.questions.is_empty() || !self.ui.rt.snapshot.approval.batch.is_empty()
    }

    /// Put the UI's last frame on `terminal`, cursor and all.
    pub fn show<B: ratatui::backend::Backend + std::io::Write>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
    ) -> Result<()> {
        let (frame, cursor) = self.ui.last_frame();
        let bounds = terminal
            .draw(|f| {
                let area = f.area().intersection(frame.area);
                let buffer = f.buffer_mut();
                for y in area.top()..area.bottom() {
                    for x in area.left()..area.right() {
                        buffer[(x, y)] = frame[(x, y)].clone();
                    }
                }
                self.ui.rt.diagrams.reserve(f);
                if let Some(cursor) = &cursor {
                    f.set_cursor_position((cursor.x, cursor.y));
                }
            })?
            .area;
        self.ui
            .rt
            .diagrams
            .present(terminal.backend_mut(), bounds)?;
        Ok(())
    }

    /// Take UI verb `verb`. `None` when it is not one: the caller's.
    /// `Some` holds what it prints: nothing for an action.
    pub async fn verb(&mut self, verb: &str, words: &mut Words) -> Result<Option<(String, bool)>> {
        let mut out = String::new();
        let mut quit = false;
        match verb {
            "type" => quit = self.press(&typed(&words.text("type needs text")?)).await?,
            "cmd" => quit = self.submit(&words.text("cmd needs a line")?).await?,
            "key" => {
                let keys = keys(&std::mem::take(&mut words.words))?;
                quit = self.press(&keys).await?;
            }
            "paste" => {
                let text = words.content("paste needs text, or @file")?;
                self.ui.paste(&text).await?;
            }
            "mouse" => {
                use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
                let kind = match words.positional("mouse needs a gesture")?.as_str() {
                    "click" | "down" => MouseEventKind::Down(MouseButton::Left),
                    "drag" => MouseEventKind::Drag(MouseButton::Left),
                    "up" => MouseEventKind::Up(MouseButton::Left),
                    "wheel-up" => MouseEventKind::ScrollUp,
                    "wheel-down" => MouseEventKind::ScrollDown,
                    _ => {
                        return Err(anyhow!(
                            "mouse takes click, down, drag, up, wheel-up or wheel-down"
                        ));
                    }
                };
                let column = words.positional("mouse needs a column")?.parse()?;
                let row = words.positional("mouse needs a row")?.parse()?;
                self.mouse_event(MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                })
                .await?;
            }
            "resize" => {
                // `resize 72 26` or `resize 72x26`.
                let mut sizes = words
                    .words
                    .drain(..)
                    .flat_map(|w| w.split('x').map(str::to_string).collect::<Vec<_>>())
                    .map(|w| w.parse::<u16>());
                let (Some(Ok(width)), Some(Ok(height)), None) =
                    (sizes.next(), sizes.next(), sizes.next())
                else {
                    return Err(anyhow!("resize takes a width and a height: 72 26 or 72x26"));
                };
                self.resize(width, height).await?;
            }
            "theme" => {
                let name = words.positional("theme takes a theme's name")?;
                self.theme(&name).await?;
            }
            "screen" => {
                let styles = words.flag("--styles");
                let region = words.value("--region")?;
                let frame = self.ui.frame()?;
                let area = match region {
                    Some(id) => region_of(&frame, &id)?,
                    None => (0, 0, frame.width, frame.height),
                };
                header(&mut out, &frame, area);
                if styles {
                    write_styles(&mut out, &frame, area);
                } else {
                    write_rows(&mut out, &frame, area);
                }
                out.push_str("--- end\n");
            }
            "state" => {
                let frame = self.ui.frame()?;
                let value = serde_json::json!({
                    "width": frame.width,
                    "height": frame.height,
                    "frame_id": frame.frame_id,
                    "mode": frame.state.mode,
                    "focus": frame.state.focus,
                    "modals": frame.state.modals,
                    "hidden_panels": frame.state.hidden_panels,
                    "regions": frame.regions,
                    "cursor": frame.cursor,
                    "session": self.ui.rt.snapshot.session_id,
                    "observation": self.ui.rt.snapshot.observation.as_ref().map(|child| serde_json::json!({
                        "initialized": child.initialized,
                        "ended": child.ended,
                        "messages": child.view.transcript.messages.len(),
                        "queued": child.view.queue.len(),
                    })),
                    "permission_mode": self.ui.rt.snapshot.permission.current_mode,
                    "questions": self.ui.rt.snapshot.questions.len(),
                    "approvals": self.ui.rt.snapshot.approval.batch.len(),
                    "status": self.ui.rt.snapshot.daemon.status,
                });
                out = serde_json::to_string_pretty(&value)? + "\n";
            }
            _ => return Ok(None),
        }
        words.done()?;
        Ok(Some((out, quit)))
    }

    /// Press `keys`. `true` when one asked the UI to quit.
    async fn press(&mut self, keys: &[KeyChord]) -> Result<bool> {
        for key in keys {
            if self.ui.press(key).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Switch to theme `name`, as `/theme <name>` does.
    async fn theme(&mut self, name: &str) -> Result<()> {
        anyhow::ensure!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
            "theme takes a theme's name"
        );
        let set = self
            .ui
            .eval(&format!(
                "if pcall(rb.ui.theme.set_theme, '{name}') then return true end \
                 return table.concat(rb.ui.theme.list(), ', ')"
            ))
            .await?;
        match set {
            serde_json::Value::Bool(true) => Ok(()),
            other => Err(anyhow!(
                "no theme {name:?}: one of {}",
                other.as_str().unwrap_or("")
            )),
        }
    }

    /// The screen as a picture for a file named `name`: SVG, or PNG made
    /// from it by `rsvg-convert`.
    pub fn snapshot(&mut self, name: &str) -> Result<Vec<u8>> {
        let svg = self.ui.snapshot_svg()?;
        match Path::new(name).extension().and_then(|e| e.to_str()) {
            Some("svg") => Ok(svg.into_bytes()),
            Some("png") => {
                use std::io::Write as _;
                use std::process::{Command, Stdio};
                let mut child = Command::new("rsvg-convert")
                    // Twice the size: a one-pixel border stays sharp when a
                    // page scales the picture down.
                    .args(["--format", "png", "--zoom", "2"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .context("a PNG needs rsvg-convert (librsvg) on PATH; write .svg instead")?;
                let mut stdin = child.stdin.take().context("rsvg-convert's stdin")?;
                // Written from a thread: the picture can outgrow the pipe
                // while its output fills the other one.
                let feed = std::thread::spawn(move || stdin.write_all(svg.as_bytes()));
                let output = child.wait_with_output()?;
                feed.join().map_err(|_| anyhow!("feeding rsvg-convert"))??;
                anyhow::ensure!(
                    output.status.success(),
                    "rsvg-convert failed: {}",
                    output.status
                );
                Ok(output.stdout)
            }
            _ => Err(anyhow!("snapshot writes a .svg or a .png file")),
        }
    }
}

/// The keys `words` name: `enter`, `down`, `C-c`, `S-Tab`, `y`, or the
/// spec's `<Enter>`. A shell reads an unquoted `<Down>` as a redirect, so
/// the bare names say the same.
fn keys(words: &[String]) -> Result<Vec<KeyChord>> {
    let mut keys = Vec::new();
    for word in words {
        let word = if word.starts_with('<') || word.chars().count() == 1 {
            word.clone()
        } else {
            format!("<{word}>")
        };
        let parsed = crate::lua::parse_lua_key(&word)
            .with_context(|| format!("no key {word:?}: write enter, C-c, S-Tab, <Down> or y"))?;
        keys.extend(parsed.0);
    }
    anyhow::ensure!(
        !keys.is_empty(),
        "key needs at least one key, such as enter"
    );
    Ok(keys)
}

fn chord(key: &str) -> KeyChord {
    KeyChord {
        key: key.to_string(),
        ctrl: false,
        alt: false,
        shift: false,
    }
}

/// The keys that type `text`, one per character.
fn typed(text: &str) -> Vec<KeyChord> {
    text.chars()
        .map(|c| {
            if c == ' ' {
                return chord("space");
            }
            let (key, shift) = canonical_char_key(c, false, false);
            KeyChord {
                shift,
                ..chord(&key.to_string())
            }
        })
        .collect()
}

type Area = (u16, u16, u16, u16);

/// The rectangle of region `id`, the last one painted when several are.
fn region_of(frame: &UiFrame, id: &str) -> Result<Area> {
    frame
        .regions
        .iter()
        .rev()
        .find(|r| r.id == id)
        .map(|r| (r.x, r.y, r.width, r.height))
        .ok_or_else(|| {
            let mut ids: Vec<&str> = frame
                .regions
                .iter()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            anyhow!("no region {id:?} on screen: {}", ids.join(", "))
        })
}

fn header(out: &mut String, frame: &UiFrame, (x, y, w, h): Area) {
    let _ = write!(
        out,
        "--- {}x{} frame {} mode {}",
        frame.width, frame.height, frame.frame_id, frame.state.mode
    );
    if (x, y, w, h) != (0, 0, frame.width, frame.height) {
        let _ = write!(out, " region {w}x{h} at {x},{y}");
    }
    if let Some(focus) = &frame.state.focus {
        let _ = write!(out, " focus {focus}");
    }
    if !frame.state.modals.is_empty() {
        let _ = write!(out, " modals {}", frame.state.modals.join(","));
    }
    if let Some(cursor) = &frame.cursor {
        let _ = write!(out, " cursor {},{}", cursor.x, cursor.y);
    }
    out.push('\n');
}

/// The cells of row `row` of `area`.
fn cells_of(frame: &UiFrame, (x, y, w, _): Area, row: u16) -> &[rb_ipc::ui_inspection::UiCell] {
    let width = usize::from(frame.width);
    let start = usize::from(y + row) * width + usize::from(x);
    let end = (start + usize::from(w)).min(usize::from(y + row + 1) * width);
    &frame.cells[start.min(end)..end]
}

fn write_rows(out: &mut String, frame: &UiFrame, area: Area) {
    for row in 0..area.3 {
        let text: String = cells_of(frame, area, row)
            .iter()
            .filter(|c| !c.skip)
            .map(|c| c.symbol.as_str())
            .collect();
        out.push_str(text.trim_end());
        out.push('\n');
    }
}

/// Each row with text or style, then its styled runs: the columns, the
/// colors and the modifiers of each run that is not the terminal's default.
fn write_styles(out: &mut String, frame: &UiFrame, area: Area) {
    for y in 0..area.3 {
        let row = cells_of(frame, area, y);
        let text: String = row
            .iter()
            .filter(|c| !c.skip)
            .map(|c| c.symbol.as_str())
            .collect();
        let mut runs = Vec::new();
        let mut x = 0;
        while x < row.len() {
            let cell = &row[x];
            let key = (&cell.fg, &cell.bg, cell.modifiers);
            let start = x;
            while x < row.len() && (&row[x].fg, &row[x].bg, row[x].modifiers) == key {
                x += 1;
            }
            if cell.fg == "Reset" && cell.bg == "Reset" && cell.modifiers == 0 {
                continue;
            }
            let mut run = format!("{start}-{}", x - 1);
            if cell.fg != "Reset" {
                let _ = write!(run, " fg={}", cell.fg);
            }
            if cell.bg != "Reset" {
                let _ = write!(run, " bg={}", cell.bg);
            }
            if cell.modifiers != 0 {
                let _ = write!(run, " {}", modifiers(cell.modifiers));
            }
            runs.push(run);
        }
        let text = text.trim_end();
        if text.is_empty() && runs.is_empty() {
            continue;
        }
        let _ = writeln!(out, "{:>3} {text}", area.1 + y);
        if !runs.is_empty() {
            let _ = writeln!(out, "    {}", runs.join("; "));
        }
    }
}

fn modifiers(bits: u16) -> String {
    const NAMES: [&str; 9] = [
        "bold",
        "dim",
        "italic",
        "underlined",
        "slow_blink",
        "rapid_blink",
        "reversed",
        "hidden",
        "crossed_out",
    ];
    NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .map(|(_, name)| *name)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests;
