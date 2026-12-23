//! What UI Lua asks of the runtime, and the calls that only ask:
//! `rb.ui.input`, `rb.ui.clipboard`, `rb.ui.notify`, `rb.ui.edit_file`,
//! `rb.ui.desktop_notify` and `rb.ui.msg_claim`.
//!
//! Lua runs on the loop's thread in the middle of the runtime's own work, so a
//! call cannot change the runtime. It queues an [`UiEffect`] and the runtime
//! takes it up before its next Lua call and before the next frame. Reads of
//! the input buffer go to a mirror the runtime refreshes before it calls Lua.

use super::super::*;
use super::spec;
use super::statusline::ui_doc;
use mlua::{UserData, UserDataMethods};
use rb_lua::doc::{Phase, bind};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Warn,
    Error,
}

impl ToastLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// A `rb.ui.notify` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    pub text: String,
    pub level: ToastLevel,
    /// `None` when the call named no time.
    pub timeout_ms: Option<u64>,
    pub desktop: bool,
    /// Who called, as the notice's `source`.
    pub source: String,
}

/// What a Lua call asks the runtime to do.
#[derive(Debug)]
pub enum UiEffect {
    RequestRedraw,
    /// `rb.ui.request_redraw_after`: a frame once this many milliseconds passed.
    RedrawAfter(u64),
    InputSet {
        text: String,
        cursor: usize,
    },
    InputInsert(String),
    /// `rb.ui.input.select`: the input's selection as ordered byte offsets,
    /// or `None` to drop it.
    InputSelect(Option<(usize, usize)>),
    InputSubmit,
    /// `rb.ui.action.run`: an action by name, run when the loop can wait.
    RunAction(String),
    /// `rb.ui.focus.panel` (`Some`) and `rb.ui.focus.input` (`None`).
    Focus(Option<String>),
    /// `rb.ui.agent.steer`: sent when the loop can wait.
    Steer {
        child_id: String,
        message: String,
    },
    /// `rb.ui.ipc.send`: a typed request, sent when the loop can wait. The
    /// reply and the events it causes arrive as `server.event` handlers.
    SendIpc(rb_ipc::ClientRequest, Option<IpcClaim>),
    /// `rb.ui.session.resume`: open the saved session and switch to it,
    /// optionally at the message a transcript search found.
    ResumeSession(String, Option<String>),
    /// `rb.ui.session.attach`: switch to another live tree, guarded as a
    /// resume is, when the loop can wait.
    AttachSession(String),
    /// `rb.ui.session.focus`: the view of a child of the session (`Some`),
    /// or back to the session itself (`None`), when the loop can wait.
    FocusChild(Option<String>),
    /// `rb.ui.question.answer` and `rb.ui.question.decline`: sent when the
    /// loop can wait.
    AnswerQuestion {
        id: String,
        choice: String,
        values: Option<serde_json::Map<String, serde_json::Value>>,
    },
    /// `rb.ui.agent.resume`: sent when the loop can wait.
    Resume {
        child_id: String,
        message: String,
    },
    /// `rb.ui.agent.apply`: apply or discard an isolated child's changes,
    /// sent when the loop can wait.
    ApplyChild {
        child_id: String,
        paths: Option<Vec<String>>,
        discard: bool,
    },
    /// `rb.ui.agent.changes`: ask for an isolated child's file changes,
    /// sent when the loop can wait.
    ListChildChanges {
        child_id: String,
    },
    /// `rb.ui.agent.open` and `rb.ui.agent.back`: the UI action name
    /// (`agent.open.<id>` or `agent.back`), run when the loop can wait.
    AgentNav(String),
    /// `rb.ui.transcript.load_earlier`: ask the daemon for the messages
    /// before the first one the transcript holds.
    LoadEarlier,
    /// `rb.ui.transcript.report`: append a command answer block to the
    /// transcript.
    Report(rb_schema::transcript::ContentBlock),
    Notify(Toast),
    /// `rb.ui.edit_file`: the terminal goes to the editor on that file, in
    /// place. The loop runs it where it runs the other editor jobs.
    EditFile(std::path::PathBuf),
    /// `rb.ui.desktop_notify`: a terminal notification, nothing on screen.
    DesktopNotify {
        text: String,
        title: Option<String>,
    },
    /// `rb.ui.picker.open`.
    OpenPicker(Box<super::overlay::PickerSpec>),
    /// `rb.ui.picker.close`, or a picker's `ctx.close()`.
    ClosePicker {
        id: Option<String>,
    },
    /// `rb.ui.picker.refresh`: the new items of an open fixed-list picker.
    RefreshPicker {
        id: String,
        items: Vec<super::overlay::PickerItem>,
        /// The entry the highlight moves to, counted in the new list, when
        /// the caller named one.
        selected: Option<usize>,
        /// The group of the picker's list the items replace, when the caller
        /// named one: the whole list otherwise.
        group: Option<String>,
    },
    /// `rb.ui.win.open`.
    WinOpen(Box<super::win::WinSpec>),
    /// `rb.ui.win.update`: the whole spec after the patch.
    WinUpdate(Box<super::win::WinSpec>),
    /// `rb.ui.win.show` and `hide`.
    WinShow {
        id: crate::win_geometry::WinId,
        shown: bool,
    },
    WinFocus(crate::win_geometry::WinId),
    WinClose(crate::win_geometry::WinId),
    WinRedraw(crate::win_geometry::WinId),
    /// `rb.ui.approval.answer`: the front card answered from Lua. Runs when
    /// the loop can wait, like every call that sends to the daemon, which
    /// builds the decision from the spec against the card that is live by
    /// then.
    ApprovalAnswer {
        id: String,
        spec: super::approval::AnswerSpec,
    },
    /// `rb.ui.approval.edit`: the call's input rewritten before it is
    /// answered. Applied at once, like the card's own editor would.
    ApprovalEdit {
        id: String,
        args: serde_json::Value,
    },
    /// `rb.ui.approval.expand`: toggle the card's folded body.
    ApprovalExpand,
    /// `rb.ui.approval.cycle_grant`: the always line's next stop.
    ApprovalCycleGrant,
    /// A replaced card's `card.close(id)`: hand this one card back to the
    /// native card. The surface marks the id declined — the replacement's
    /// `hide` fires, the native card draws it again, and a batch that moves
    /// on clears the mark.
    ApprovalCardClose {
        id: String,
    },
}

#[derive(Default)]
pub struct EffectQueue {
    queue: Mutex<VecDeque<UiEffect>>,
    next_id: AtomicU64,
}

impl EffectQueue {
    pub fn push(&self, effect: UiEffect) {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(effect);
    }

    /// Every effect asked for so far, oldest first.
    pub fn drain(&self) -> Vec<UiEffect> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// A number no other call got, for the ids of modals and pickers.
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// The input buffer as Lua last saw it. `cursor` is a byte offset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputMirror {
    pub browsing_history: bool,
    pub text: String,
    pub cursor: usize,
    /// The selection, ordered byte offsets, set only by
    /// `rb.ui.input.select`. Every text change drops it.
    pub selection: Option<(usize, usize)>,
}

/// How `rb.ui.clipboard.copy` reaches a clipboard.
#[derive(Clone)]
pub struct ClipboardCopy(pub std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>);

/// How long a copy may hold the UI before it counts as failed.
const COPY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

impl Default for ClipboardCopy {
    fn default() -> Self {
        Self(std::sync::Arc::new(|text: &str| {
            let (done, wait) = std::sync::mpsc::channel();
            let text = text.to_string();
            // The helper may run a program and wait for it. A thread of its
            // own keeps a program that hangs from holding the loop past
            // `COPY_WAIT`.
            std::thread::spawn(move || {
                let _ = done.send(crate::clipboard::copy_to_clipboard(&text).is_ok());
            });
            wait.recv_timeout(COPY_WAIT).unwrap_or(false)
        }))
    }
}

/// How `rb.ui.open_url` launches the host's URL handler. The launcher is
/// injected so a test never opens a browser; the checks around it
/// (`runtime::login_url::launch_login_url`) run either way.
#[derive(Clone)]
pub struct UrlOpener(pub UrlLauncher);

/// A function that hands a URL to the host's handler.
pub type UrlLauncher = std::sync::Arc<dyn Fn(&str) -> std::io::Result<()> + Send + Sync>;

impl Default for UrlOpener {
    fn default() -> Self {
        Self(std::sync::Arc::new(
            crate::runtime::login_url::spawn_login_url,
        ))
    }
}

/// The most text one `rb.ui.input.set` or `insert` may carry.
const MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_NOTIFY_BYTES: usize = 2000;
pub const DEFAULT_TOAST_MS: u64 = 4000;
const MAX_TOAST_MS: u64 = 600_000;

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    register_input(lua, ui, registries)?;
    register_clipboard(lua, ui, registries)?;
    register_open_url(lua, ui, registries)?;
    register_notify(lua, ui, registries)?;
    register_desktop_notify(lua, ui, registries)?;
    register_msg_claim(lua, ui, registries)?;
    register_autocomplete(lua, ui, registries)?;
    register_ipc(lua, ui, registries)?;
    register_session(lua, ui, registries)?;

    let effects = registries.effects.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.request_redraw",
            "fun()",
            "Request another frame through the UI's normal draw pacing; does not draw immediately.",
        ),
        move |_, ()| {
            effects.push(UiEffect::RequestRedraw);
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.request_redraw_after",
            "fun(ms: number)",
            "Request a frame once `ms` milliseconds have passed (rounded up, then clamped to 16..60000), without a render loop in between. A panel that shows a clock calls it from its render while the clock runs. The earliest pending request holds.",
        ),
        // A float, so a wake computed from fractional seconds is not refused
        // as an integer conversion. Only NaN and the infinities have no frame.
        move |_, ms: f64| {
            if !ms.is_finite() {
                return Err(mlua::Error::RuntimeError(format!(
                    "rb.ui.request_redraw_after: ms must be finite, got {ms}"
                )));
            }
            // Clamped into 16..=60000 first, so the cast cannot truncate.
            let ms = ms.ceil().clamp(16.0, 60_000.0) as u64;
            effects.push(UiEffect::RedrawAfter(ms));
            Ok(())
        },
    )?;

    let config_dir = registries.config_dir.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.config_dir",
            "fun(): string",
            "The directory this client loaded the user's config from: `RUSTBUCKET_CONFIG_DIR`, else `~/.config/rustbucket`. The user's `init.lua` lives there. Empty in a host built without one.",
        ),
        move |_, ()| {
            let dir = config_dir.get().cloned().unwrap_or_default();
            Ok(dir.to_string_lossy().into_owned())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.edit_file",
            "fun(path: string): boolean",
            "Open `path` in $VISUAL / $EDITOR (vi when neither is set), in place: the terminal is handed to the editor and the UI repaints when it exits. Nothing is copied and nothing is written by this program. False when there is no file at `path`: nothing opens and nothing is created. After editing the config's `init.lua`, a toast says how the change is applied (`/reload` for the daemon's sessions, a restart for the UI).",
        ),
        move |_, path: String| {
            let who = "rb.ui.edit_file";
            if path.trim().is_empty() {
                return Err(spec::error(who, "path is empty"));
            }
            let path = std::path::PathBuf::from(path);
            if !path.is_file() {
                return Ok(false);
            }
            effects.push(UiEffect::EditFile(path));
            Ok(true)
        },
    )?;

    let transcript = lua.create_table()?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &transcript,
        ui_doc(
            "rb.ui.transcript.load_earlier",
            "fun()",
            "Ask the daemon for the messages before the first one `state.transcript.messages` holds. An open, an attach and a rewind send the newest messages only, and `state.transcript.earlier` counts the rest. They arrive in front of `messages` on a later frame. Asking again before they arrive asks nothing more.",
        ),
        move |_, ()| {
            effects.push(UiEffect::LoadEarlier);
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &transcript,
        ui_doc(
            "rb.ui.transcript.report",
            "fun(block: table)",
            "Append a `command_notice` block to the transcript, drawn by the `content.command_notice` renderer, and nothing else: no notice event, no toast. The block is what a command's `{ kind = \"notice\" }` result holds beyond `kind`: `command`, `title`, `status`, `lines`, `table` and `sections`. This is how the msg layer's `transcript` view shows a message.",
        ),
        move |_, block: Table| {
            let who = "rb.ui.transcript.report";
            let json = rb_lua::json::from_lua(&mlua::Value::Table(block))
                .map_err(|e| spec::error(who, e))?;
            let block = crate::lua::render_node::command_notice_block(json)
                .map_err(|e| spec::error(who, e.to_string()))?;
            effects.push(UiEffect::Report(block));
            Ok(())
        },
    )?;
    ui.set("transcript", transcript)?;

    let view = registries.diagnostics_view.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.diagnostics",
            "fun(): { severity: 'error'|'warning'|'info', message: string, source: string?, kind: string, registry_id: string? }[]",
            "The UI's diagnostics, oldest first, as the UI tab of `/health` and a panel's `ctx.diagnostics` show them: load problems, conflicts and failed callbacks. Current as of the start of the calling callback.",
        ),
        move |lua, ()| {
            let view = view.lock().map_err(lock_err)?;
            match &view.1 {
                serde_json::Value::Null => Ok(Value::Table(lua.create_table()?)),
                rows => super::super::json::json_to_lua_value(lua, rows),
            }
        },
    )?;

    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.unix_ms",
            "fun(): integer",
            "Unix time in milliseconds, for deadlines sent by the daemon.",
        ),
        |_, ()| Ok(rb_schema::time::unix_ms_now()),
    )?;

    let origin = std::time::Instant::now();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.monotonic_ms",
            "fun(): number",
            "Monotonic milliseconds (including fractions) since this host registered its UI API. Use differences for cooperative render time slicing, not wall-clock time.",
        ),
        move |_, ()| Ok(origin.elapsed().as_secs_f64() * 1000.0),
    )?;

    let options = registries.options.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.spinner",
            "fun(): { frame: string, interval_ms: integer }",
            "The spinner clock (`rb.opt.ui.spinner`) as it stands: the frame that shows now and how long one frame lasts. The same clock puts the frame in `state.ui.spinner` each redraw; call this where no `ctx.state` reaches, like a window's render.",
        ),
        move |lua, ()| {
            let clock = options.lock().map_err(lock_err)?.spinner.clone();
            let out = lua.create_table()?;
            out.set("frame", clock.frame())?;
            out.set("interval_ms", clock.interval().as_millis() as i64)?;
            Ok(out)
        },
    )
}

fn register_input(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let input: Table = ui.get("input")?;

    let mirror = registries.input.clone();
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.get",
            "fun(): { text: string, cursor: integer, browsing_history: boolean, selection: { start: integer, stop: integer }? }",
            "The text in the input box, the cursor (a byte offset on a character boundary), whether Down can recall a newer entry or restore the draft (`browsing_history`), and the selection, when one is set (`start` and `stop` are byte offsets, `stop` exclusive).",
        ),
        move |lua, ()| {
            let mirror = mirror.lock().map_err(lock_err)?.clone();
            let out = lua.create_table()?;
            out.set("text", mirror.text)?;
            out.set("cursor", mirror.cursor)?;
            out.set("browsing_history", mirror.browsing_history)?;
            if let Some((start, stop)) = mirror.selection {
                let sel = lua.create_table()?;
                sel.set("start", start)?;
                sel.set("stop", stop)?;
                out.set("selection", sel)?;
            }
            Ok(out)
        },
    )?;

    let (mirror, effects) = (registries.input.clone(), registries.effects.clone());
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.set",
            "fun(text: string, cursor: integer?)",
            "Put text in the input box for the user to read and send. The cursor goes to the end unless a byte offset on a character boundary is given.",
        ),
        move |_, (text, cursor): (String, Option<i64>)| {
            let who = "rb.ui.input.set";
            if text.len() > MAX_INPUT_BYTES {
                return Err(spec::error(
                    who,
                    format!("text is over {MAX_INPUT_BYTES} bytes"),
                ));
            }
            let cursor = match cursor {
                None => text.len(),
                Some(at) => {
                    let at = usize::try_from(at)
                        .map_err(|_| spec::error(who, format!("cursor {at} is negative")))?;
                    if at > text.len() {
                        return Err(spec::error(
                            who,
                            format!(
                                "cursor {at} is past the end of the text ({} bytes)",
                                text.len()
                            ),
                        ));
                    }
                    if !text.is_char_boundary(at) {
                        return Err(spec::error(
                            who,
                            format!("cursor {at} is not on a character boundary"),
                        ));
                    }
                    at
                }
            };
            *mirror.lock().map_err(lock_err)? = InputMirror {
                browsing_history: false,
                text: text.clone(),
                cursor,
                selection: None,
            };
            effects.push(UiEffect::InputSet { text, cursor });
            Ok(())
        },
    )?;

    let (mirror, effects) = (registries.input.clone(), registries.effects.clone());
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.insert",
            "fun(text: string)",
            "Insert text into the input box at the cursor.",
        ),
        move |_, text: String| {
            let mut mirror = mirror.lock().map_err(lock_err)?;
            if mirror.text.len() + text.len() > MAX_INPUT_BYTES {
                return Err(spec::error(
                    "rb.ui.input.insert",
                    format!("the text would pass {MAX_INPUT_BYTES} bytes"),
                ));
            }
            let at = mirror.cursor.min(mirror.text.len());
            mirror.text.insert_str(at, &text);
            mirror.cursor = at + text.len();
            mirror.selection = None;
            drop(mirror);
            effects.push(UiEffect::InputInsert(text));
            Ok(())
        },
    )?;

    let (mirror, effects) = (registries.input.clone(), registries.effects.clone());
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.select",
            "fun(start: integer?, stop: integer?)",
            "Select `start..stop` (byte offsets, `stop` exclusive, either order) in the input box; `select()` with no arguments drops the selection, as `start == stop` does. Offsets must sit on character boundaries, like the cursor.",
        ),
        move |_, (start, stop): (Option<i64>, Option<i64>)| {
            let who = "rb.ui.input.select";
            let sel = match (start, stop) {
                (Some(a), Some(b)) => {
                    let (a, b) = (
                        usize::try_from(a)
                            .map_err(|_| spec::error(who, format!("offset {a} is negative")))?,
                        usize::try_from(b)
                            .map_err(|_| spec::error(who, format!("offset {b} is negative")))?,
                    );
                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                    if lo == hi { None } else { Some((lo, hi)) }
                }
                (None, None) => None,
                _ => {
                    return Err(spec::error(
                        who,
                        "select takes both offsets, or none to drop the selection",
                    ));
                }
            };
            let mut mirror = mirror.lock().map_err(lock_err)?;
            if let Some((lo, hi)) = sel {
                let len = mirror.text.len();
                let bad = |what: &str, at: usize| {
                    spec::error(
                        who,
                        format!("{what} offset {at} is outside the text ({len} bytes)"),
                    )
                };
                if lo > len {
                    return Err(bad("start", lo));
                }
                if hi > len {
                    return Err(bad("stop", hi));
                }
                if !mirror.text.is_char_boundary(lo) {
                    return Err(spec::error(
                        who,
                        format!("start offset {lo} is not on a character boundary"),
                    ));
                }
                if !mirror.text.is_char_boundary(hi) {
                    return Err(spec::error(
                        who,
                        format!("stop offset {hi} is not on a character boundary"),
                    ));
                }
            }
            mirror.selection = sel;
            drop(mirror);
            effects.push(UiEffect::InputSelect(sel));
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &input,
        ui_doc(
            "rb.ui.input.submit",
            "fun()",
            "Send what is in the input box, as Enter does in insert mode.",
        ),
        move |_, ()| {
            effects.push(UiEffect::InputSubmit);
            Ok(())
        },
    )
}

/// `rb.ui.autocomplete`: the popup's own keys, as calls a replacement or a
/// keymap can make. Each queues the same action the captured key runs, once
/// the current call is done.
fn register_autocomplete(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let ac = lua.create_table()?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &ac,
        ui_doc(
            "rb.ui.autocomplete.next",
            "fun()",
            "Select the next row of the autocomplete popup, wrapping.",
        ),
        move |_, ()| {
            effects.push(UiEffect::RunAction("autocomplete.next".into()));
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &ac,
        ui_doc(
            "rb.ui.autocomplete.prev",
            "fun()",
            "Select the previous row of the autocomplete popup, wrapping.",
        ),
        move |_, ()| {
            effects.push(UiEffect::RunAction("autocomplete.prev".into()));
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &ac,
        ui_doc(
            "rb.ui.autocomplete.accept",
            "fun(submit?: boolean)",
            "Insert the popup's selected row. `submit = true` also sends the line, as Enter does.",
        ),
        move |_, submit: Option<bool>| {
            let name = if submit.unwrap_or(false) {
                "autocomplete.accept_submit"
            } else {
                "autocomplete.accept"
            };
            effects.push(UiEffect::RunAction(name.into()));
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &ac,
        ui_doc(
            "rb.ui.autocomplete.close",
            "fun()",
            "Dismiss the popup and keep the input as typed.",
        ),
        move |_, ()| {
            effects.push(UiEffect::RunAction("autocomplete.close".into()));
            Ok(())
        },
    )?;
    ui.raw_set("autocomplete", ac)
}

fn register_clipboard(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let clipboard = lua.create_table()?;
    let copier = registries.clipboard.clone();
    bind(
        lua,
        &clipboard,
        ui_doc(
            "rb.ui.clipboard.copy",
            "fun(text: string): boolean",
            "Copy text to the clipboard by the platform tool, or by OSC 52 where there is none. False when no way worked.",
        ),
        move |_, text: String| {
            let copy = copier.lock().map_err(lock_err)?.0.clone();
            Ok(copy(&text))
        },
    )?;

    bind(
        lua,
        &clipboard,
        ui_doc(
            "rb.ui.clipboard.text",
            "fun(): string?",
            "Read the clipboard's text by the platform tool (`wl-paste`, `xclip`, `xsel`, `pbpaste`), up to 1 MiB. Nil when no tool holds a clipboard or what it holds is not text. Never waits longer than three seconds.",
        ),
        move |_, ()| Ok(crate::clipboard::read_clipboard_text()),
    )?;
    ui.set("clipboard", clipboard)
}

fn register_open_url(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let opener = registries.url_opener.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.open_url",
            "fun(url: string): string",
            "Hand a URL to the host's browser, when the URL is an http(s) one with a host and carries no control or edge whitespace. Returns the status line to draw: \"Browser opened; complete sign-in there\", or what went wrong. Nothing is opened for any other URL.",
        ),
        move |_, url: String| {
            let open = opener.lock().map_err(lock_err)?.0.clone();
            Ok(crate::runtime::login_url::url_action(
                &url,
                'o',
                |url: &str| crate::runtime::login_url::launch_login_url(url, |url: &str| open(url)),
                |_: &str| -> Result<(), std::convert::Infallible> {
                    unreachable!("the open arm never copies")
                },
            ))
        },
    )
}

fn register_notify(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let effects = registries.effects.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.notify",
            "fun(n: { text: string, level: string?, timeout_ms: integer?, desktop: boolean? })",
            "Show a notice. `level` is info (default), warn or error. Without `timeout_ms` the msg layer, when it claims the notice, picks a time from the level and the length of the text; the native toast stays 4000. Without a msg layer's claim (rb.ui.msg_claim) it draws a toast at the top right. To pass long or code content (`detail`) put it in `rb.ui.msg.notify`: a toast stays short. `desktop = true` also sends the terminal notification the notify plugin is set to, by OSC 9, OSC 777 or the bell.",
        ),
        move |lua, n: Table| {
            let who = "rb.ui.notify";
            spec::only_keys(&n, who, &["text", "level", "timeout_ms", "desktop"])?;
            let text = spec::string(&n, who, "text")?
                .ok_or_else(|| spec::error(who, "field 'text' is required"))?;
            if text.trim().is_empty() {
                return Err(spec::error(who, "field 'text' is empty"));
            }
            if text.len() > MAX_NOTIFY_BYTES {
                return Err(spec::error(
                    who,
                    format!("field 'text' is over {MAX_NOTIFY_BYTES} bytes"),
                ));
            }
            let level = match spec::string(&n, who, "level")?.as_deref() {
                None | Some("info") => ToastLevel::Info,
                Some("warn") => ToastLevel::Warn,
                Some("error") => ToastLevel::Error,
                Some(other) => {
                    return Err(spec::error(
                        who,
                        format!("field 'level' is {other:?}, expected info, warn or error"),
                    ));
                }
            };
            let timeout_ms = match spec::integer(&n, who, "timeout_ms")? {
                None => None,
                Some(ms) if (1..=MAX_TOAST_MS as i64).contains(&ms) => Some(ms as u64),
                Some(ms) => {
                    return Err(spec::error(
                        who,
                        format!("field 'timeout_ms' is {ms}, expected 1 to {MAX_TOAST_MS}"),
                    ));
                }
            };
            let desktop = spec::boolean(&n, who, "desktop")?.unwrap_or(false);
            let source = rb_lua::attribution::effective(lua).owner.key();
            effects.push(UiEffect::Notify(Toast {
                text,
                level,
                timeout_ms,
                desktop,
                source,
            }));
            Ok(())
        },
    )
}

/// What `rb.ui.msg_claim` returns: a handle that gives the claim back.
struct MsgClaimHandle {
    registries: UiRegistries,
    /// The callback this handle put in. A claim another call replaced is not
    /// this handle's to take.
    callback: String,
}

impl UserData for MsgClaimHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| {
            release_msg_claim(&this.registries, &this.callback);
            Ok(())
        });
        methods.add_meta_method("__tostring", |_, _, ()| Ok("ui-msg-claim"));
    }
}

/// Give the claim of `callback` back, when it still stands.
fn release_msg_claim(registries: &UiRegistries, callback: &str) {
    if let Ok(mut slot) = registries.msg_claim.lock() {
        slot.release(callback);
    }
    if let Ok(mut callbacks) = registries.callbacks.lock() {
        callbacks.remove(callback);
    }
}

fn register_msg_claim(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.msg_claim",
            "fun(fn: fun(msg: { text: string, title: string?, level: string, kind: string, source: string, desktop: boolean? })): table",
            "Claim the host's notices: while the claim stands, daemon notices, host notices, rb.ui.notify calls and UI callback failures reach `fn` instead of drawing a native toast. `kind` is daemon, error or notify, `level` info, warn or error, `source` who the notice came from. A call of `fn` that fails falls back to the native toast for that notice. Returns a handle with `remove()`.",
        )
        .phase(Phase::Reg),
        move |lua, func: mlua::Function| {
            let who = "rb.ui.msg_claim";
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            let callback = regs
                .msg_claim
                .lock()
                .map_err(lock_err)?
                .next_callback();
            regs.callbacks
                .lock()
                .map_err(lock_err)?
                .register(lua, callback.clone(), func)?;
            if let Ok(mut slot) = regs.msg_claim.lock() {
                slot.set(MsgClaim {
                    callback: callback.clone(),
                    owner,
                });
            }
            Ok(MsgClaimHandle {
                registries: regs.clone(),
                callback,
            })
        },
    )
}

fn register_desktop_notify(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let effects = registries.effects.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.desktop_notify",
            "fun(text: string, opts: { title: string? }?)",
            "Raise a terminal notification, whatever the UI shows: OSC 777, OSC 9 or the bell, by the `terminal` option of the `notify` plugin. `opts.title` names the sender in the notification (OSC 777 only).",
        ),
        move |_, (text, opts): (String, Option<Table>)| {
            let who = "rb.ui.desktop_notify";
            if text.trim().is_empty() {
                return Err(spec::error(who, "text is empty"));
            }
            if text.len() > MAX_NOTIFY_BYTES {
                return Err(spec::error(
                    who,
                    format!("text is over {MAX_NOTIFY_BYTES} bytes"),
                ));
            }
            let mut title = None;
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["title"])?;
                title = spec::string(opts, who, "title")?;
            }
            effects.push(UiEffect::DesktopNotify { text, title });
            Ok(())
        },
    )
}

/// An `Error` event a `rb.ui.ipc.send` call asked for: the request's name
/// and the Lua function that takes the failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpcClaim {
    pub name: String,
    pub callback: String,
}

/// `rb.ui.session`: calls about saved sessions.
fn register_session(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let session = lua.create_table()?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &session,
        ui_doc(
            "rb.ui.session.resume",
            "fun(session_id: string, message_id?: string)",
            "Open the saved session `session_id` and switch to it, when the loop can wait: the daemon attaches this client to it and the transcript is replaced. An optional message_id focuses that message, loading earlier pages as needed. Without it selecting the session already open attaches to it again.",
        ),
        move |_, (session_id, message_id): (String, Option<String>)| {
            if session_id.trim().is_empty() {
                return Err(spec::error("rb.ui.session.resume", "session_id is empty"));
            }
            if message_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err(spec::error("rb.ui.session.resume", "message_id is empty"));
            }
            effects.push(UiEffect::ResumeSession(session_id, message_id));
            Ok(())
        },
    )?;
    super::live::register(lua, &session, registries)?;
    ui.set("session", session)
}

/// `rb.ui.ipc`: queue a typed client request from any Lua callback. The
/// loop sends it when it can wait, the shape a command result's
/// `ctx.ipc.request` builds, and the reply and the events it causes reach
/// the `server.event` handlers that listed the variant.
fn register_ipc(lua: &Lua, ui: &Table, registries: &UiRegistries) -> mlua::Result<()> {
    let ipc = lua.create_table()?;
    let effects = registries.effects.clone();
    let callbacks = registries.callbacks.clone();
    let roots = registries.plugin_roots.clone();
    bind(
        lua,
        &ipc,
        ui_doc(
            "rb.ui.ipc.send",
            "fun(name: string, payload: table?, opts: { claim_error: fun(message: string) }?)",
            "Send a client request to the daemon, when the loop can wait: `rb.ui.ipc.send(\"ListModels\")`, or `rb.ui.ipc.send(\"SetModel\", { session_id = \"…\", model = \"zai/glm-5\" })`. The name is the request variant (`rb-ipc`'s `ClientRequest`, PascalCase), the payload its fields. An unknown name or a wrong payload is a Lua error at the call. The reply and the events it causes arrive through `rb.ui.on(\"server.event\", fn, { types = { \"ModelList\" } })`; a handler that wants them must list the variants. `opts.claim_error` takes the request's failure: until the matching reply event arrives (`SessionList` for `ListSessions`, `TurnList` for `ListTurns`, `SessionSearchResults` for `SearchSessions`, `SessionDeleted` for `DeleteSession`, `SessionExported` for `ExportSession`) or the first `Error` event does, an `Error` event is kept out of the transcript and `claim_error(message)` is called with its text instead. The reply of a claimed request stays out of the transcript too: the caller says what it means. One claim stands per request name; a newer send replaces it.",
        ),
        move |lua, (name, payload, opts): (String, Option<Table>, Option<Table>)| {
            let who = "rb.ui.ipc.send";
            let mut fields = serde_json::Map::new();
            if let Some(payload) = &payload {
                for pair in payload.pairs::<String, Value>() {
                    let (key, value) = pair?;
                    fields.insert(
                        key,
                        lua_value_to_json_serde(value).map_err(mlua::Error::external)?,
                    );
                }
            }
            // The protocol's tagged form, `{ Name = payload }`; a variant
            // with no fields is the bare name. A call with a payload answers
            // the tagged form's error alone, which names the field it lacks;
            // a call without one falls back to the bare name.
            let request = serde_json::Value::Object(serde_json::Map::from_iter([(
                name.clone(),
                serde_json::Value::Object(std::mem::take(&mut fields)),
            )]));
            let parsed = if payload.is_some() {
                serde_json::from_value::<rb_ipc::ClientRequest>(request)
            } else {
                serde_json::from_value::<rb_ipc::ClientRequest>(request).or_else(|_| {
                    serde_json::from_value::<rb_ipc::ClientRequest>(serde_json::Value::String(
                        name.clone(),
                    ))
                })
            }
            .map_err(|e| mlua::Error::RuntimeError(format!("{who}: {e}")))?;
            if crate::runtime::owner_only(&parsed) {
                return Err(spec::error(
                    who,
                    format!(
                        "{name} is the owner's alone: type /selfdev or /swap cancel in the input box"
                    ),
                ));
            }
            // The user's settings are the owner's code's to write: the
            // shipped UI, the user's own files and the plugins the user
            // chose, the host. Not a project's files or plugins, which may
            // not set what a user's settings hold (auto's reviewer).
            if crate::runtime::saves_settings(&parsed) {
                use crate::claims::PluginRootKind;
                let owner = rb_lua::attribution::effective(lua).owner;
                let allowed = match &owner {
                    rb_lua::Owner::Host | rb_lua::Owner::User => true,
                    rb_lua::Owner::Plugin(plugin) => matches!(
                        roots.lock().map_err(lock_err)?.get(plugin).copied(),
                        Some(
                            PluginRootKind::Bundled
                                | PluginRootKind::User
                                | PluginRootKind::Session
                        )
                    ),
                    rb_lua::Owner::Project => false,
                };
                if !allowed {
                    return Err(spec::error(
                        who,
                        format!(
                            "{name} writes the user's settings: a project's code cannot send \
                             it ({})",
                            owner.key()
                        ),
                    ));
                }
            }
            let claim = match opts {
                None => None,
                Some(opts) => {
                    for pair in opts.pairs::<String, Value>() {
                        let (key, _) = pair?;
                        if key != "claim_error" {
                            return Err(spec::error(who, format!("unknown option '{key}'")));
                        }
                    }
                    match opts.get::<Value>("claim_error")? {
                        Value::Nil => None,
                        Value::Function(f) => {
                            static NEXT: AtomicU64 = AtomicU64::new(1);
                            let callback =
                                format!("ipc.claim.{}", NEXT.fetch_add(1, Ordering::Relaxed));
                            callbacks.lock().map_err(lock_err)?.register(
                                lua,
                                callback.clone(),
                                f,
                            )?;
                            Some(IpcClaim { name, callback })
                        }
                        _ => {
                            return Err(spec::error(who, "claim_error must be a function"));
                        }
                    }
                }
            };
            effects.push(UiEffect::SendIpc(parsed, claim));
            Ok(())
        },
    )?;
    ui.set("ipc", ipc)
}
