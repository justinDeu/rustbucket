//! `rb.test.ui` (`lua-api.md` 20.4, `plugins.md` 13.1): the UI half of a
//! plugin's specs.
//!
//! A UI spec runs in a spec VM ([`rb_lua::spec::SpecVm`]), apart from the UI.
//! `rb.test.ui` builds the UI the user runs, from the bundled UI plugins and
//! the plugin under test, with no terminal and no daemon, and returns a
//! handle that presses keys, runs commands, delivers daemon events and reads
//! what the UI drew and sent.
//!
//! The UI lives on a thread of its own with its own runtime: the runtime and
//! its Lua VM are not `Send`, and the spec VM's actor must not block on them.

use super::*;
use mlua::{IntoLua, Table, Value as LuaValue};
use rb_lua::actor::waiting_function;
use rb_lua::spec::{FileReport, Report, SpecHost, SpecVm, run_file, spec_files};
use rb_lua::{PluginRoot, json};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What to run.
pub struct UiSpecRun<'a> {
    /// The plugin under test: a directory with a `plugin.json` and `tests/`.
    pub plugin_dir: &'a Path,
    /// The files of the bundled plugins: what the binary embeds.
    pub bundle: Bundle,
    /// A directory the run may fill. The caller removes it.
    pub scratch: &'a Path,
    /// Only the tests whose file or name contains this text.
    pub filter: Option<&'a str>,
}

/// Run every `tests/*_ui_spec.lua` of the plugin, each file on a VM of its
/// own.
pub async fn run_ui_specs(run: UiSpecRun<'_>) -> Report {
    let plugin_dir = match std::fs::canonicalize(run.plugin_dir) {
        Ok(dir) => dir,
        Err(e) => {
            return Report {
                files: vec![FileReport {
                    file: run.plugin_dir.to_string_lossy().to_string(),
                    error: Some(format!("no such plugin directory: {e}")),
                    cases: Vec::new(),
                }],
            };
        }
    };
    let mut report = Report::default();
    for (index, path) in spec_files(&plugin_dir, true).iter().enumerate() {
        let scratch = run.scratch.join(format!("ui{index}"));
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        report
            .files
            .push(spec_file(run.plugin_dir, run.bundle, &scratch, &file, run.filter).await);
    }
    report
}

/// Run the one `tests/<file>` UI spec of the plugin: the per-file piece of
/// [`run_ui_specs`], for a caller that runs each file as a test of its own.
/// `None` when the plugin has no UI spec of that name — the caller names a
/// file it expects to be there.
#[cfg(test)]
pub(crate) async fn ui_spec_file(
    plugin_dir: &Path,
    bundle: Bundle,
    scratch: &Path,
    file: &str,
) -> Option<FileReport> {
    let canonical = std::fs::canonicalize(plugin_dir).ok()?;
    let known = spec_files(&canonical, true).into_iter().any(|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy() == file)
    });
    if !known {
        return None;
    }
    Some(spec_file(plugin_dir, bundle, scratch, file, None).await)
}

/// One spec file: the harness its cases build their UIs through, and the
/// file's report. `dir` names the plugin under test as the caller did; the
/// harness takes the directory resolved, so the plugin's own files read the
/// same whatever form the caller passed.
async fn spec_file(
    dir: &Path,
    bundle: Bundle,
    scratch: &Path,
    file: &str,
    filter: Option<&str>,
) -> FileReport {
    let path = dir.join("tests").join(file);
    let display = path.to_string_lossy().to_string();
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let setup = |vm: &SpecVm| -> mlua::Result<UiHost> {
        let host = Arc::new(UiHarness {
            plugin_dir: resolved,
            bundle,
            scratch: scratch.to_path_buf(),
            uis: Mutex::new(BTreeMap::new()),
            next: AtomicU64::new(1),
        });
        install(vm, &host)?;
        Ok(UiHost(host))
    };
    run_file(&path, &display, filter, setup).await
}

// ---------------------------------------------------------------------------
// The UI on its thread
// ---------------------------------------------------------------------------

type Reply = Result<Value, String>;
type Work = Box<
    dyn for<'a> FnOnce(
            &'a mut crate::runtime::HeadlessUi,
        ) -> Pin<Box<dyn Future<Output = Reply> + 'a>>
        + Send,
>;

struct Job {
    work: Work,
    reply: tokio::sync::oneshot::Sender<Reply>,
}

/// A headless UI and the thread that owns it.
struct UiThread {
    jobs: Option<tokio::sync::mpsc::UnboundedSender<Job>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl UiThread {
    /// Start the thread and build the UI on it. The UI is built there
    /// because it is not `Send`.
    fn start(
        plugins: Vec<UiPlugin>,
        bundle: Bundle,
        config_dir: PathBuf,
        size: (u16, u16),
    ) -> Result<Self, String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let join = std::thread::Builder::new()
            .name("rb-ui-spec".to_string())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("no runtime for the UI: {e}")));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let mut ui =
                        match crate::runtime::HeadlessUi::new(plugins, bundle, config_dir, size) {
                            Ok(ui) => ui,
                            Err(e) => {
                                let _ = ready_tx.send(Err(format!("{e:#}")));
                                return;
                            }
                        };
                    let _ = ready_tx.send(Ok(()));
                    while let Some(Job { work, reply }) = rx.recv().await {
                        let _ = reply.send(work(&mut ui).await);
                    }
                });
            })
            .map_err(|e| format!("cannot start the UI thread: {e}"))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                jobs: Some(tx),
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err("the UI thread ended before it was ready".to_string())
            }
        }
    }

    /// Queue `work` now and return the wait for its answer.
    fn ask<F>(&self, work: F) -> impl Future<Output = Reply> + Send + 'static + use<F>
    where
        F: for<'a> FnOnce(
                &'a mut crate::runtime::HeadlessUi,
            ) -> Pin<Box<dyn Future<Output = Reply> + 'a>>
            + Send
            + 'static,
    {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let sent = match &self.jobs {
            Some(jobs) => jobs
                .send(Job {
                    work: Box::new(work),
                    reply,
                })
                .map_err(|_| "the UI is gone".to_string()),
            None => Err("the UI is gone".to_string()),
        };
        async move {
            sent?;
            answer.await.map_err(|_| "the UI is gone".to_string())?
        }
    }
}

impl Drop for UiThread {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

// ---------------------------------------------------------------------------
// The harness of one spec file
// ---------------------------------------------------------------------------

struct UiHarness {
    plugin_dir: PathBuf,
    bundle: Bundle,
    scratch: PathBuf,
    uis: Mutex<BTreeMap<u64, Arc<UiThread>>>,
    next: AtomicU64,
}

struct UiHost(Arc<UiHarness>);

impl SpecHost for UiHost {
    fn after_case(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        let uis: Vec<Arc<UiThread>> = std::mem::take(&mut *lock(&self.0.uis))
            .into_values()
            .collect();
        Box::pin(async move {
            // The threads end on drop, which waits for them.
            let _ = tokio::task::spawn_blocking(move || drop(uis)).await;
        })
    }
}

impl UiHarness {
    fn ui(&self, table: &Table) -> mlua::Result<Arc<UiThread>> {
        let handle: u64 = table.get("_handle")?;
        lock(&self.uis).get(&handle).cloned().ok_or_else(|| {
            mlua::Error::RuntimeError(
                "this UI belongs to a test that is over: build it inside the test".to_string(),
            )
        })
    }
}

/// The options of `rb.test.ui`.
#[derive(Debug, Default)]
struct UiOpts {
    plugins: Vec<String>,
    opts: BTreeMap<String, Value>,
    size: Option<(u16, u16)>,
    /// Files of the user's config directory.
    files: BTreeMap<String, String>,
    /// Plugin directories in it, loaded as plugins of the session.
    plugin_dirs: Vec<String>,
}

impl UiOpts {
    fn parse(value: Value) -> Result<Self, String> {
        let map = match value {
            Value::Null => Map::new(),
            Value::Object(map) => map,
            _ => return Err("the options must be a table".to_string()),
        };
        let mut out = UiOpts::default();
        for (key, value) in map {
            match key.as_str() {
                "plugins" => out.plugins = strings(&value, "plugins")?,
                "plugin_dirs" => out.plugin_dirs = strings(&value, "plugin_dirs")?,
                "opts" => {
                    let opts = value
                        .as_object()
                        .ok_or("`opts` must map plugin names to tables")?;
                    for (plugin, table) in opts {
                        if !table.is_object() {
                            return Err(format!("`opts[{plugin:?}]` must be a table"));
                        }
                        out.opts.insert(plugin.clone(), table.clone());
                    }
                }
                "size" => {
                    let dim = |name: &str| -> Result<u16, String> {
                        value
                            .get(name)
                            .and_then(Value::as_u64)
                            .and_then(|n| u16::try_from(n).ok())
                            .filter(|n| *n > 0)
                            .ok_or_else(|| format!("`size.{name}` must be a positive integer"))
                    };
                    out.size = Some((dim("width")?, dim("height")?));
                }
                "files" => {
                    let files = value.as_object().ok_or("`files` must map paths to text")?;
                    for (path, text) in files {
                        let text = text
                            .as_str()
                            .ok_or_else(|| format!("`files[{path:?}]` must be a string"))?;
                        out.files.insert(path.clone(), text.to_string());
                    }
                }
                "grants" => {
                    return Err(
                        "`grants` is not supported: the UI has no grant approvals yet".to_string(),
                    );
                }
                other => {
                    return Err(format!(
                        "unknown option `{other}`. The options are plugins, plugin_dirs, \
                         opts, size and files"
                    ));
                }
            }
        }
        Ok(out)
    }
}

fn strings(value: &Value, what: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("`{what}` must be a list of strings"))?
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_string)
                .ok_or_else(|| format!("`{what}` must be a list of strings"))
        })
        .collect()
}

/// `over` merged into `base`: objects key by key, anything else replaced.
fn merge(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(key) {
                    Some(slot) => merge(slot, value),
                    None => {
                        base.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, over) => *slot = over.clone(),
    }
}

/// The plugin in `dir` as a UI plugin of the session origin.
fn session_plugin(dir: &Path) -> Result<UiPlugin, String> {
    let manifest_path = dir.join("plugin.json");
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let manifest: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{}: no name", manifest_path.display()))?;
    let mut defaults = Map::new();
    if let Some(config) = manifest.get("config").and_then(Value::as_object) {
        for (key, spec) in config {
            if let Some(default) = spec.get("default").filter(|d| !d.is_null()) {
                defaults.insert(key.clone(), default.clone());
            }
        }
    }
    let info: rb_schema::plugin::PluginInfo = serde_json::from_value(serde_json::json!({
        "name": name,
        "version": manifest.get("version").and_then(Value::as_str).unwrap_or("0.0.0"),
        "origin": { "kind": "session" },
        "root": dir.to_string_lossy(),
        "enabled": true,
        "halves": { "ui": true },
        "depends": manifest.get("depends").cloned().unwrap_or_else(|| serde_json::json!({})),
        "keys": manifest.get("keys").cloned().unwrap_or_else(|| serde_json::json!([])),
        "opts": defaults,
    }))
    .map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    Ok(UiPlugin {
        info,
        root: PluginRoot::Dir(dir.to_path_buf()),
    })
}

/// The plugins the UI of a spec loads: the bundled UI plugins, the plugin
/// under test in place of the one of its name or after them, and the
/// plugins `plugin_dirs` names, with `opts` merged over their defaults.
fn ui_plugins(
    harness: &UiHarness,
    opts: &UiOpts,
    config_dir: &Path,
) -> Result<Vec<UiPlugin>, String> {
    let sources = UiPluginSources {
        bundle: harness.bundle,
        config_dir: config_dir.to_path_buf(),
    };
    let mut plugins = sources.bundled();
    for name in &opts.plugins {
        let key = format!("plugins/{name}/plugin.json");
        if !harness.bundle.iter().any(|(path, _)| *path == key) {
            return Err(format!("`plugins`: there is no bundled plugin {name:?}"));
        }
    }
    let mut extra = vec![session_plugin(&harness.plugin_dir)?];
    for rel in &opts.plugin_dirs {
        extra.push(session_plugin(&config_dir.join(rel))?);
    }
    for plugin in extra {
        match plugins.iter().position(|p| p.name() == plugin.name()) {
            Some(at) => plugins[at] = plugin,
            None => plugins.push(plugin),
        }
    }
    for (name, over) in &opts.opts {
        // A runtime component's options are `rb.opt.<name>`: the harness
        // sets them at the top of `init.lua`.
        if let Some(component) = rb_lua::config_runtime::component(name) {
            let init = config_dir.join("init.lua");
            let rest = std::fs::read_to_string(&init).unwrap_or_default();
            let source = rb_lua::config_runtime::opt_source(component, over);
            std::fs::write(&init, format!("{source}{rest}")).map_err(|e| e.to_string())?;
            continue;
        }
        let plugin = plugins
            .iter_mut()
            .find(|p| p.name() == name)
            .ok_or_else(|| format!("`opts`: no plugin {name:?} has a UI half here"))?;
        merge(&mut plugin.info.opts, over);
    }
    Ok(plugins)
}

/// The event a spec wrote. An empty Lua table has no kind, so it is read as
/// the empty list the event wants when it does not read as an empty object.
fn event_from(json: Value) -> Result<rb_ipc::ServerEvent, String> {
    fn lists(value: Value) -> Value {
        match value {
            Value::Object(map) if map.is_empty() => Value::Array(Vec::new()),
            Value::Object(map) => {
                Value::Object(map.into_iter().map(|(k, v)| (k, lists(v))).collect())
            }
            Value::Array(items) => Value::Array(items.into_iter().map(lists).collect()),
            other => other,
        }
    }
    match serde_json::from_value(json.clone()) {
        Ok(event) => Ok(event),
        Err(first) => {
            serde_json::from_value(lists(json)).map_err(|_| format!("not a ServerEvent: {first}"))
        }
    }
}

/// The optional `state` argument: a table, or nothing.
fn state_arg(value: &LuaValue, what: &str) -> mlua::Result<Option<Value>> {
    match json::from_lua(value).map_err(|e| arg_error(what, e))? {
        Value::Null => Ok(None),
        other => Ok(Some(other)),
    }
}

struct JsonOut(Value);

impl IntoLua for JsonOut {
    fn into_lua(self, lua: &mlua::Lua) -> mlua::Result<LuaValue> {
        json::to_lua_plain(lua, &self.0)
    }
}

fn arg_error(what: &str, message: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{what}: {message}"))
}

/// Install `rb.test.ui` on the spec VM.
fn install(vm: &SpecVm, harness: &Arc<UiHarness>) -> mlua::Result<()> {
    let lua = vm.lua();
    let rb = vm.rb()?;
    let test = match rb.get::<LuaValue>("test")? {
        LuaValue::Table(table) => table,
        _ => {
            let table = lua.create_table()?;
            rb.set("test", table.clone())?;
            table
        }
    };
    let methods = lua.create_table()?;

    let open = {
        let harness = harness.clone();
        waiting_function(lua, "rb.test.ui", move |_, opts: LuaValue| {
            let opts =
                UiOpts::parse(json::from_lua(&opts)?).map_err(|e| arg_error("rb.test.ui", e))?;
            let harness = harness.clone();
            let handle = harness.next.fetch_add(1, Ordering::SeqCst);
            let dir = harness.scratch.join(format!("u{handle}"));
            // The directory is the user's config directory: `init.lua`,
            // `lua/` modules and plugin directories go in it.
            let config_dir = dir.join("config");
            for (rel, text) in &opts.files {
                let target = config_dir.join(rel);
                if rel.split('/').any(|part| part == "..") || rel.starts_with('/') {
                    return Err(arg_error(
                        "rb.test.ui",
                        format!("{rel:?} leaves the test directory"),
                    ));
                }
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| arg_error("rb.test.ui", e))?;
                }
                std::fs::write(&target, text).map_err(|e| arg_error("rb.test.ui", e))?;
            }
            std::fs::create_dir_all(&config_dir).map_err(|e| arg_error("rb.test.ui", e))?;
            let plugins =
                ui_plugins(&harness, &opts, &config_dir).map_err(|e| arg_error("rb.test.ui", e))?;
            let size = opts.size.unwrap_or((100, 30));
            let bundle = harness.bundle;
            Ok(async move {
                // The UI starts on a thread of its own; waiting for it here
                // blocks no one that matters.
                let started = tokio::task::spawn_blocking(move || {
                    UiThread::start(plugins, bundle, config_dir, size)
                })
                .await
                .map_err(|e| format!("rb.test.ui: {e}"))?
                .map_err(|e| format!("rb.test.ui: {e}"))?;
                lock(&harness.uis).insert(handle, Arc::new(started));
                Ok::<_, String>(JsonOut(serde_json::json!({ "_handle": handle })))
            })
        })?
    };

    macro_rules! method {
        ($name:literal, |$ui:ident| $body:expr) => {{
            let harness = harness.clone();
            let function = waiting_function(lua, concat!("u:", $name), move |_, this: Table| {
                let $ui = harness.ui(&this)?;
                let future = $body;
                Ok(async move {
                    future
                        .await
                        .map(JsonOut)
                        .map_err(|e| format!("u:{}: {e}", $name))
                })
            })?;
            methods.set($name, vm.guarded(function)?)?;
        }};
        ($name:literal, $args:ty, |$ui:ident, $a:ident| $body:expr) => {{
            let harness = harness.clone();
            let function = waiting_function(
                lua,
                concat!("u:", $name),
                move |_, (this, $a): (Table, $args)| {
                    let $ui = harness.ui(&this)?;
                    let future = $body;
                    Ok(async move {
                        future
                            .await
                            .map(JsonOut)
                            .map_err(|e| format!("u:{}: {e}", $name))
                    })
                },
            )?;
            methods.set($name, vm.guarded(function)?)?;
        }};
    }

    method!("frame", |ui| {
        ui.ask(move |ui| {
            Box::pin(async move {
                serde_json::to_value(ui.frame().map_err(|e| format!("{e:#}"))?)
                    .map_err(|e| e.to_string())
            })
        })
    });
    method!("resize", (u16, u16), |ui, a| {
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.resize(a.0, a.1).map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("paste", String, |ui, text| {
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.paste(&text).await.map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("render", (String, LuaValue), |ui, a| {
        let (panel, state) = a;
        let state = state_arg(&state, "u:render")?;
        ui.ask(move |ui| {
            Box::pin(async move {
                let node = ui
                    .render_panel(&panel, state)
                    .map_err(|e| format!("{e:#}"))?;
                serde_json::to_value(node).map_err(|e| e.to_string())
            })
        })
    });
    method!("press", (String, Option<Table>), |ui, args| {
        let (keys, expected) = args;
        let expected = expected
            .map(|t| -> mlua::Result<(u64, u64, u64)> {
                Ok((
                    t.get("instance_id")?,
                    t.get("frame_id")?,
                    t.get("action_id")?,
                ))
            })
            .transpose()?;
        if keys.len() > 4096 {
            return Err(arg_error("u:press", "key sequence exceeds 4 KiB"));
        }
        let sequence = parse_lua_key(&keys).map_err(|e| arg_error("u:press", format!("{e:#}")))?;
        ui.ask(move |ui| {
            Box::pin(async move {
                if let Some((instance, frame, action)) = expected {
                    ui.check_frame(instance, frame, action)
                        .map_err(|e| format!("{e:#}"))?;
                }
                for chord in &sequence.0 {
                    ui.press(chord).await.map_err(|e| format!("{e:#}"))?;
                }
                Ok(Value::Null)
            })
        })
    });
    method!("advance", u64, |ui, ms| {
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.advance(ms).await.map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("command", String, |ui, line| {
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.command(&line).await.map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("receive", LuaValue, |ui, event| {
        let json = json::from_lua(&event).map_err(|e| arg_error("u:receive", e))?;
        let event = event_from(json).map_err(|e| arg_error("u:receive", e))?;
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.receive(event).await.map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("statusline", LuaValue, |ui, state| {
        let state = state_arg(&state, "u:statusline")?;
        ui.ask(move |ui| {
            Box::pin(async move {
                let rows = ui
                    .panel_text("statusline", state)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Value::String(rows.join("\n").trim().to_string()))
            })
        })
    });
    method!("text", (Option<String>, LuaValue), |ui, a| {
        let (panel, state) = a;
        let state = state_arg(&state, "u:text")?;
        ui.ask(move |ui| {
            Box::pin(async move {
                let rows = match panel {
                    Some(panel) => ui.panel_text(&panel, state),
                    None => ui.screen(),
                }
                .map_err(|e| format!("{e:#}"))?;
                Ok(serde_json::json!(rows))
            })
        })
    });
    method!("eval", String, |ui, source| {
        ui.ask(move |ui| {
            Box::pin(async move { ui.eval(&source).await.map_err(|e| format!("{e:#}")) })
        })
    });
    method!("notifications", |ui| {
        ui.ask(move |ui| Box::pin(async move { Ok(serde_json::json!(ui.notices())) }))
    });
    method!("sent", |ui| {
        ui.ask(move |ui| Box::pin(async move { Ok(Value::Array(ui.sent())) }))
    });
    method!("clipboard", |ui| {
        ui.ask(move |ui| Box::pin(async move { Ok(serde_json::json!(ui.copied())) }))
    });
    method!("opened", |ui| {
        ui.ask(move |ui| Box::pin(async move { Ok(serde_json::json!(ui.opened())) }))
    });
    method!("diagnostics", |ui| {
        ui.ask(move |ui| Box::pin(async move { Ok(ui.diagnostics()) }))
    });

    method!("plugin_event", (String, String, LuaValue), |ui, a| {
        let (plugin, name, payload) = a;
        let payload = json::from_lua(&payload).map_err(|e| arg_error("u:plugin_event", e))?;
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.plugin_event(plugin, name, payload)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("focus", bool, |ui, focused| {
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.focus(focused).await.map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });
    method!("reply", (usize, LuaValue, Option<String>), |ui, a| {
        let (request, reply, error) = a;
        let reply = json::from_lua(&reply).map_err(|e| arg_error("u:reply", e))?;
        ui.ask(move |ui| {
            Box::pin(async move {
                ui.reply(request, reply, error)
                    .await
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Value::Null)
            })
        })
    });

    // In the design and nothing backs it yet: it fails with what is missing.
    let function = lua.create_function(move |_, _: mlua::MultiValue| {
        Err::<(), _>(mlua::Error::RuntimeError(
            "u:refused: not available yet: the client does not judge the requests of a plugin's \
             UI half yet"
                .to_string(),
        ))
    })?;
    methods.set("refused", vm.guarded(function)?)?;

    let make: mlua::Function = lua
        .load(
            "local open, methods = ...\n\
             return function(opts)\n\
               return setmetatable(open(opts), { __index = methods })\n\
             end",
        )
        .set_name("=rb.test.ui")
        .call((open, methods))?;
    test.set("ui", vm.guarded(make)?)?;
    Ok(())
}

#[cfg(test)]
mod tests;

impl UiLuaHost {
    /// Run `source` as the user's own code and return what it returns as
    /// JSON.
    pub(crate) fn eval_json(&self, source: &str) -> Result<Value> {
        let budget = self.vm.budgets().callback;
        let root = rb_lua::Root::new(rb_lua::Owner::User, "spec eval");
        let value: mlua::Value = self
            .vm
            .call_as(root, budget, "the chunk ran too long", || {
                self.lua.load(source).set_name("=spec eval").eval()
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        json::from_lua(&value).map_err(|e| anyhow::anyhow!("the result is not data: {e}"))
    }
}
