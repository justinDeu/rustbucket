//! `rb.opt` in the UI VM, and the `rb.opt.ui.*` domains the UI applies.
//!
//! Every domain is registered here, so the user writes one `init.lua` for the
//! daemon, the session and the UI. The UI applies the `ui.*` domains. The rest
//! are checked and kept, as the daemon applies them. The files assign while
//! they load; the loader applies the `ui.*` patches once every plugin has
//! registered what they name.
use super::*;
use rb_lua::config::{ConfigCollector, LiveOptions};
use serde_json::Value as Json;

/// Namespaces another VM owns, and the VM that owns each. They exist and take
/// calls here without doing anything.
const INERT: &[(&str, &str)] = &[
    ("on", "session"),
    ("emit", "session"),
    ("tools", "session"),
    ("prompt", "session"),
    ("permissions", "session"),
    ("agents", "session"),
    ("commands", "session"),
    ("spawn", "session"),
    ("exec", "session"),
    ("rpc", "session"),
    ("hooks", "session"),
    ("skills", "session"),
    ("inject", "session"),
    ("team_template", "session"),
    ("pipeline", "session"),
    ("session", "session"),
    ("store", "session"),
    ("http", "session"),
    ("process", "session"),
    ("async", "session"),
    ("timer", "session"),
    ("fs", "session"),
    ("env", "session"),
    ("path", "session"),
    ("text", "session"),
    ("model", "session"),
    ("ask", "session"),
    ("notify", "session"),
    ("trust", "session"),
    ("providers", "daemon"),
    ("auth", "daemon"),
    ("sessions", "daemon"),
];

/// `rb.vm`, and the namespaces of the other VMs.
pub(super) fn install_inert(lua: &Lua) -> mlua::Result<()> {
    let vm = lua.create_table()?;
    vm.set("kind", "ui")?;
    vm.set("scratch", false)?;
    rb_lua::rb_table(lua)?.set("vm", vm)?;
    for (name, owner) in INERT {
        rb_lua::inert::install(lua, name, owner)?;
    }
    Ok(())
}

pub(super) fn install_options(lua: &Lua) -> mlua::Result<LiveOptions> {
    let mut collector = ConfigCollector::default();
    let strings = |e: String| mlua::Error::RuntimeError(e);
    collector.remove(
        "plugins",
        "rb.opt.plugins is removed: list the plugins in rb.plugins.setup({ spec = { ... } }), \
         with `enabled = false` to turn one off and `opts = { ... }` for its options",
    );
    rb_lua::config_models::register_model_options(&mut collector).map_err(strings)?;
    rb_lua::config_extensions::register_permission_options(&mut collector).map_err(strings)?;
    rb_lua::config_runtime::register_runtime_options(&mut collector).map_err(strings)?;
    rb_lua::config_session::register_session_options(&mut collector).map_err(strings)?;
    rb_lua::config_tools::register_tool_options(&mut collector, 30_000).map_err(strings)?;
    collector
        .register(
            "turn",
            rb_schema::config::TurnOptions {
                max_continuations: 3,
            },
            |_| Ok(()),
        )
        .map_err(strings)?;
    rb_lua::config_mcp::register(&mut collector, rb_lua::config_mcp::defaults())
        .map_err(strings)?;
    rb_lua::config_ui::register_ui_options(&mut collector).map_err(strings)?;
    rb_lua::config_prompt::register_prompt_options(&mut collector).map_err(strings)?;
    collector.install(lua)
}

/// Who wrote a patch: the owner of its file, and whether that is the
/// project's local file.
#[derive(Clone, PartialEq, Eq)]
struct Origin {
    owner: rb_lua::Owner,
    local: bool,
}

impl Origin {
    fn of(origin: &rb_schema::config::ConfigOrigin, local: bool) -> Self {
        let owner = rb_lua::Owner::from_key(&origin.layer);
        let local = local && owner == rb_lua::Owner::Project;
        Self { owner, local }
    }
}

impl UiLuaHost {
    /// Apply what the files set under `rb.opt.ui`. Runs once, after every
    /// plugin has loaded, so a theme, a layout or a panel a plugin registers
    /// can be named. The warnings the assignments made (a key a surface's
    /// schema does not declare) land in `problems`, none of them an error.
    pub(super) fn apply_ui_options(&self, problems: &mut Vec<UiLoadProblem>) -> Result<()> {
        let host = self;
        host.log_patches(false);
        let taken = host.options.take();
        let effective = taken.effective;
        let mut warnings = std::mem::take(
            &mut *host
                .option_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        warnings.extend(taken.warnings);
        for warning in warnings {
            problems.push(UiLoadProblem {
                plugin: None,
                file: Some(warning.origin.source),
                message: warning.message,
                error: false,
            });
        }
        let logged = std::mem::take(&mut *host.patch_log.lock().unwrap_or_else(|e| e.into_inner()));
        let mut options = Json::Object(Default::default());
        // The patches in runs of one origin, so each run applies as the file
        // that wrote it and ranks as that file does.
        let mut runs: Vec<(Origin, Json)> = Vec::new();
        for (local, patch) in logged {
            if let Some(path) = patch.path.strip_prefix("ui.") {
                options[path] = rb_schema::config::patched(&options[path], &patch.value);
                let origin = Origin::of(&patch.origin, local);
                if runs.last().is_none_or(|(last, _)| *last != origin) {
                    runs.push((origin, Json::Object(Default::default())));
                }
                let (_, run) = runs.last_mut().expect("pushed above");
                run[path] = rb_schema::config::patched(&run[path], &patch.value);
            }
        }
        {
            let mut ui = host.registries.options.lock().unwrap();
            if options.get("autocomplete").is_some() {
                ui.autocomplete.fold(&effective["ui.autocomplete"]);
            }
            if options.get("input").is_some() {
                ui.input = fold_input_options(&effective["ui.input"]);
            }
            if options.get("panels").is_some() {
                let panels: rb_schema::config::PanelOptions =
                    serde_json::from_value(effective["ui.panels"].clone())?;
                ui.hidden_panels = panels.default_hidden;
            }
            if options.get("key_hints").is_some() {
                ui.key_hints = serde_json::from_value(effective["ui.key_hints"].clone())?;
            }
            if options.get("timing").is_some() {
                let timing = serde_json::from_value(effective["ui.timing"].clone())?;
                ui.timing = super::UiTiming::from_options(&timing);
            }
            // The surface options the spec files declare fold in leniently:
            // a spec option may hold a function (parked as a marker string
            // until a surface evaluates it), and a value of the wrong shape
            // leaves what was there rather than failing the load.
            if options.get("spinner").is_some() {
                let value = &effective["ui.spinner"];
                let frames = value
                    .get("frames")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let interval = value
                    .get("interval_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(100);
                ui.spinner.set_options(&frames, interval);
            }
            if options.get("diagrams").is_some() {
                host.diagrams
                    .lock()
                    .unwrap()
                    .configure(effective["ui.diagrams"].clone());
            }
            if options.get("scrollbar").is_some() {
                let value = &effective["ui.scrollbar"];
                if let Some(track) = value
                    .get("track")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    ui.scrollbar.track = track.to_string();
                }
                if let Some(thumb) = value
                    .get("thumb")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    ui.scrollbar.thumb = thumb.to_string();
                }
                if let Some(min) = value
                    .get("min_thumb")
                    .and_then(|v| v.as_u64())
                    .filter(|m| (1..=100).contains(m))
                {
                    ui.scrollbar.min_thumb = min as u32;
                }
            }
            if options.get("transcript").is_some() {
                let transcript = &effective["ui.transcript"];
                ui.transcript.thinking_open = transcript["roles"]["thinking"]["collapsed"] == false;
                ui.transcript.search_collapsed_thinking =
                    transcript["search_collapsed_thinking"] == true;
            }
            if options.get("transcript").is_some()
                && let Some(bar) = effective["ui.transcript"].get("scrollbar")
            {
                if let Some(enabled) = bar.get("enabled").and_then(|v| v.as_bool()) {
                    ui.transcript.scrollbar.enabled = enabled;
                }
                if let Some(side) = bar
                    .get("side")
                    .and_then(|v| v.as_str())
                    .filter(|s| *s == "left" || *s == "right")
                {
                    ui.transcript.scrollbar.side = side.to_string();
                }
                if let Some(ms) = bar.get("auto_hide_ms").and_then(|v| v.as_u64()) {
                    ui.transcript.scrollbar.auto_hide_ms = ms.min(60_000);
                }
            }
            if options.get("transcript").is_some()
                && let Some(hint) = effective["ui.transcript"].get("jump_hint")
            {
                if let Some(enabled) = hint.get("enabled").and_then(|v| v.as_bool()) {
                    ui.transcript.jump_hint.enabled = enabled;
                }
                if let Some(text) = hint.get("text").and_then(|v| v.as_str()) {
                    ui.transcript.jump_hint.text = text.to_string();
                }
            }
            if options.get("picker").is_some() {
                let value = &effective["ui.picker"];
                // Longer than eight characters is cut, not refused; a function
                // is evaluated when a picker opens.
                if let Some(prompt) = value
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty() && !rb_lua::config::is_function_marker_str(s))
                {
                    ui.picker.prompt = prompt.chars().take(8).collect();
                }
                // The same cut per picker id.
                if let Some(map) = value.get("prompts").and_then(|v| v.as_object()) {
                    for (id, prompt) in map {
                        if let Some(prompt) = prompt
                            .as_str()
                            .filter(|s| !s.is_empty() && !rb_lua::config::is_function_marker_str(s))
                        {
                            let cut: String = prompt.chars().take(8).collect();
                            ui.picker.prompts.insert(id.clone(), cut);
                        }
                    }
                }
                if let Some(shown) = value.get("scrollbar").and_then(|v| v.as_bool()) {
                    ui.picker.scrollbar = shown;
                }
                if let Some(map) = value.get("columns").and_then(|v| v.as_object()) {
                    for (id, names) in map {
                        let Some(names) = names.as_array() else {
                            continue;
                        };
                        let names: Vec<String> = names
                            .iter()
                            .filter_map(|name| name.as_str())
                            .map(str::to_string)
                            .collect();
                        if !names.is_empty() {
                            ui.picker.columns.insert(id.clone(), names);
                        }
                    }
                }
            }
        }
        if options.get("transparent").is_some() {
            let transparent: bool = serde_json::from_value(effective["ui.transparent"].clone())?;
            host.registries
                .themes
                .lock()
                .unwrap()
                .set_transparent(transparent);
        }
        if let Some(patch) = options.get("dictation") {
            apply_dictation(host, patch, &effective["ui.dictation"])?;
        }
        let function = host
            .lua
            .load(
                r#"
        return function(o)
            if o.theme and o.theme.name then rb.ui.theme.set_theme(o.theme.name) end
            if o.layout and o.layout.name then rb.ui.layout.activate(o.layout.name) end
            if o.mouse and o.mouse.enabled ~= nil then
                if o.mouse.enabled then rb.ui.mouse.enable() else rb.ui.mouse.disable() end
            end
            if o.keymaps then
                -- Bindings add to the defaults and to other plugins' keys.
                -- `replace_all` wipes them first, as `bindings` did before.
                if o.keymaps.replace_all then rb.ui.keymap.clear() end
                for _, b in ipairs(o.keymaps.bindings or {}) do
                    rb.ui.keymap.set(b.mode, b.key, b.action, {context=b.context})
                end
                for _, b in ipairs(o.keymaps.disabled or {}) do
                    rb.ui.keymap.unset(b.mode, b.key)
                end
            end
            if o.statusline then
                rb.ui.statusline.patch(o.statusline.id or 'default', o.statusline)
            end
        end
    "#,
            )
            .eval::<mlua::Function>()
            .map_err(lua_err)?;
        for (origin, run) in runs {
            let run = rb_lua::json::to_lua(&host.lua, &run).map_err(lua_err)?;
            let _window = host.vm.open_registration(origin.owner.clone());
            host.registries
                .plugin_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_project_local(origin.local);
            let outcome =
                host.vm
                    .with_root(rb_lua::Root::new(origin.owner.clone(), "rb.opt.ui"), || {
                        with_deadline(&host.lua, Instant::now() + host.vm.budgets().load, || {
                            function.call::<()>(run)
                        })
                    });
            host.registries
                .plugin_roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_project_local(false);
            outcome?;
        }
        Ok(())
    }
}

/// Fold the effective `rb.opt.ui.input` value into the runtime's mirror.
/// The spec file (`runtime/ui/options/input.json`) has already checked every
/// value the files set; this fold is defensive for the rest — a key of the
/// wrong shape keeps what the defaults say, and a parked function marker
/// (only a top-level key revives one) reads as unset.
fn fold_input_options(value: &Json) -> crate::input_layout::InputOptions {
    use crate::input_layout::{
        INPUT_STATES, InputCursor, InputOptions, InputPadding, InputStateOptions,
    };
    use crate::terminal::CursorShape;

    let mut out = InputOptions::default();
    let Some(table) = value.as_object() else {
        return out;
    };
    // A scalar key of the wrong type keeps the default; `null` is a layer's
    // way of clearing a list, and here it means unset too.
    let text = |key: &str| -> Option<String> {
        table
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .filter(|s| !rb_lua::config::is_function_marker_str(s))
            .map(str::to_string)
    };
    if let Some(border) = text("border") {
        out.border = border;
    }
    if let Some(prompt) = table
        .get("prompt")
        .and_then(|v| v.as_str())
        .filter(|s| !rb_lua::config::is_function_marker_str(s))
    {
        out.prompt = prompt.to_string();
    }
    if let Some(hints) = table.get("footer_hints").and_then(|v| v.as_bool()) {
        out.footer_hints = hints;
    }
    if let Some(style) = text("footer_style") {
        out.footer_style = style;
    }
    if let Some(frame) = table.get("frame").and_then(|v| v.as_object()) {
        let edge = |key: &str| -> Option<String> {
            frame
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| s.chars().count() <= 1 && !s.chars().any(char::is_control))
                .map(str::to_string)
        };
        if let Some(left) = edge("left") {
            out.frame.left = left;
        }
        if let Some(right) = edge("right") {
            out.frame.right = right;
        }
        if let Some(top) = edge("top") {
            out.frame.top = top;
        }
        if let Some(bottom) = edge("bottom") {
            out.frame.bottom = bottom;
        }
        if let Some(style) = frame
            .get("style")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && s.len() <= 128)
        {
            out.frame.style = style.to_string();
        }
    }
    if let Some(padding) = table.get("padding").and_then(|v| v.as_object()) {
        let side = |key: &str| -> Option<u16> {
            padding
                .get(key)
                .and_then(|v| v.as_u64())
                .filter(|n| *n <= 16)
                .map(|n| n as u16)
        };
        let mut sides = InputPadding::default();
        if let Some(left) = side("left") {
            sides.left = left;
        }
        if let Some(right) = side("right") {
            sides.right = right;
        }
        if let Some(top) = side("top") {
            sides.top = top;
        }
        if let Some(bottom) = side("bottom") {
            sides.bottom = bottom;
        }
        out.padding = sides;
    }
    if let Some(states) = table.get("states").and_then(|v| v.as_object()) {
        for key in INPUT_STATES.iter().chain(std::iter::once(&"plan")) {
            let Some(entry) = states.get(*key).and_then(|v| v.as_object()) else {
                continue;
            };
            let mut state = InputStateOptions::default();
            if let Some(border) = entry
                .get("border")
                .and_then(|v| v.as_str())
                .filter(|s| !rb_lua::config::is_function_marker_str(s))
            {
                state.border = Some(border.to_string());
            }
            if let Some(prompt) = entry
                .get("prompt")
                .and_then(|v| v.as_str())
                .filter(|s| !rb_lua::config::is_function_marker_str(s))
            {
                state.prompt = Some(prompt.to_string());
            }
            out.states.insert((*key).to_string(), state);
        }
    }
    if let Some(cursor) = table.get("cursor").and_then(|v| v.as_object()) {
        let shape = |key: &str, current: CursorShape| -> CursorShape {
            cursor
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(CursorShape::parse)
                .unwrap_or(current)
        };
        out.cursor = InputCursor {
            insert: shape("insert", out.cursor.insert),
            normal: shape("normal", out.cursor.normal),
            search: shape("search", out.cursor.search),
            picker: shape("picker", out.cursor.picker),
            blink: cursor
                .get("blink")
                .and_then(|v| v.as_bool())
                .unwrap_or(out.cursor.blink),
        };
    }
    out
}

fn apply_dictation(host: &UiLuaHost, patch: &Json, effective: &Json) -> Result<()> {
    use crate::dictation::config::{PromptSpec, expand_tilde};
    use rb_schema::config_ui::DictationOptions;
    let options: DictationOptions = serde_json::from_value(effective.clone())?;
    let mut registry = host
        .registries
        .dictation
        .lock()
        .map_err(|e| anyhow!("{e}"))?;
    let mut current = registry.config().clone();
    macro_rules! fields {
        ($patch:expr, $from:expr, $to:expr; $($field:ident),+ $(,)?) => {
            $(if $patch.get(stringify!($field)).is_some() { $to.$field = $from.$field.clone(); })+
        };
    }
    fields!(patch, options, current; enabled, mode, hold_key, tap_threshold_ms,
        hold_requires_empty_input, hotkey);
    if let Some(p) = patch.get("capture") {
        fields!(p, options.capture, current.capture; backend, device, sample_rate,
            max_seconds, mute_threshold_db);
    }
    fn prompt(
        patch: &Json,
        inline: &Option<String>,
        file: &Option<String>,
        current: &mut PromptSpec,
    ) {
        if patch.get("prompt").is_some() || patch.get("prompt_file").is_some() {
            *current = if let Some(text) = inline {
                PromptSpec::Inline(text.clone())
            } else if let Some(file) = file {
                PromptSpec::File(file.into())
            } else {
                PromptSpec::None
            };
        }
    }
    if let Some(p) = patch.get("refine") {
        fields!(p, options.refine, current.refine; enabled, engine, provider, model, temperature, command);
        prompt(
            p,
            &options.refine.prompt,
            &options.refine.prompt_file,
            &mut current.refine.prompt,
        );
    }
    if let Some(p) = patch.get("stt") {
        fields!(p, options.stt, current.stt; engine, command);
        if let Some(api_patch) = p.get("api") {
            if api_patch.is_null() {
                current.stt.api = None;
            } else if let Some(api) = options.stt.api {
                let current_api = current.stt.api.get_or_insert_default();
                fields!(api_patch, api, current_api; base_url, api_key_env, model);
            }
        }
        if let Some(p) = p.get("whisper_cpp") {
            let o = options.stt.whisper_cpp;
            fields!(p, o, current.stt.whisper_cpp; language);
            if p.get("binary").is_some() {
                current.stt.whisper_cpp.binary = o.binary.map(|p| expand_tilde(Path::new(&p)));
            }
            if p.get("model").is_some() {
                current.stt.whisper_cpp.model = o.model.map(|p| expand_tilde(Path::new(&p)));
            }
            prompt(
                p,
                &o.prompt,
                &o.prompt_file,
                &mut current.stt.whisper_cpp.prompt,
            );
        }
    }
    registry.setup(current);
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/fixtures/quiet_terminal.rs"]
mod quiet_terminal;

#[cfg(test)]
#[path = "../../../../tests/fixtures/claude_code.rs"]
mod claude_code;

#[cfg(test)]
#[path = "../../../../tests/fixtures/opencode.rs"]
mod opencode;

#[cfg(test)]
mod tests {
    use super::super::plugin_tests::{bundled, load_plan, scratch, write};
    use super::*;

    /// Whether loading `plugins` with the user's files in `dir` reports an
    /// error. A file that does not run is a problem; the UI still loads.
    fn rejects(plugins: &[UiPlugin], dir: &Path) -> bool {
        load(&UiLoadPlan::local(plugins, dir))
            .expect("the UI loads")
            .problems
            .iter()
            .any(|p| p.error)
    }

    #[test]
    fn transparent_is_off_until_the_user_turns_it_on() {
        let plugins = bundled();
        let dir = scratch();
        write(&dir, "init.lua", "");
        let plain = load_plan(&plugins, &dir);
        assert!(!plain.host.registries.themes.lock().unwrap().transparent());
        write(&dir, "init.lua", "rb.opt.ui.transparent = true");
        let loaded = load_plan(&plugins, &dir);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert!(loaded.host.registries.themes.lock().unwrap().transparent());
        write(&dir, "init.lua", "rb.opt.ui.transparent = 'yes'");
        assert!(rejects(&plugins, &dir));
    }

    #[test]
    fn opencode_acceptance_ui() {
        let dir = tempfile::tempdir().unwrap();
        opencode::copy_to(dir.path());
        let plugins = bundled();
        let loaded = load_plan(&plugins, dir.path());
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let host = &loaded.host;
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("opencode-dark")
        );
        let layouts = host.registries.layouts.lock().unwrap().clone();
        assert!(
            layouts
                .when_callbacks("opencode")
                .iter()
                .all(|(node, callback)| node == callback),
            "chrome predicates must use bounded layout facts, not clone full history"
        );
        let mut state = crate::state::TuiSnapshot::default();
        for empty in [true, false] {
            state.transcript.streaming.waiting = !empty;
            for (width, height) in [(59u16, 26), (80, 24), (120, 40), (121, 40), (160, 50)] {
                host.set_layout_viewport(width, height);
                let hidden = layouts
                    .when_callbacks("opencode")
                    .into_iter()
                    .filter_map(|(key, callback)| {
                        (!host
                            .call_layout_container_predicate(&callback, &state)
                            .unwrap())
                        .then_some(key)
                    })
                    .collect();
                let rects = layouts
                    .solve_measured_checked(
                        "opencode",
                        ratatui::layout::Rect::new(0, 0, width, height),
                        &hidden,
                        &mut |panel, width| {
                            panel.measure.as_ref().map(|source| {
                                host.call_layout_measure(
                                    source,
                                    &state,
                                    width,
                                    1,
                                    2,
                                    std::time::Instant::now() + std::time::Duration::from_secs(1),
                                )
                                .unwrap()
                            })
                        },
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(rects["input"].height, 3);
                assert_eq!(rects["statusline"].height, 2);
                assert_eq!(rects["input"].bottom(), rects["statusline"].y);
                if empty {
                    assert_eq!(rects["input"].width, (width - 4).min(75));
                    assert_eq!(rects["input"].x, (width - rects["input"].width) / 2);
                    assert!(!rects.contains_key("opencode_sidebar"));
                    assert!(rects["input"].bottom() < height - 2);
                } else {
                    assert_eq!(rects.contains_key("opencode_sidebar"), width > 120);
                    assert_eq!(
                        rects["input"].width,
                        width - 4 - if width > 120 { 42 } else { 0 }
                    );
                    if width > 120 {
                        assert_eq!(rects["opencode_sidebar"].width, 42);
                    }
                }
            }
        }
        let renderer = host
            .registries
            .panels
            .lock()
            .unwrap()
            .get("statusline")
            .unwrap()
            .renderer_id
            .clone()
            .unwrap();
        let mut snapshot = crate::state::TuiSnapshot::default();
        snapshot.model.current = Some("reported-model".into());
        let render = |mode| {
            serde_json::to_value(
                host.call_panel_render(
                    &renderer,
                    serde_json::json!({
                        "panel_id":"statusline", "area":{"width":80,"height":2},
                        "mode":mode,"scroll_offset":0,"state":snapshot.to_json().unwrap()
                    }),
                )
                .unwrap(),
            )
            .unwrap()
        };
        assert!(render("insert").to_string().contains("reported-model"));
        assert_eq!(render("approval")["height"], 0);
        let sidebar = host
            .registries
            .panels
            .lock()
            .unwrap()
            .get("opencode_sidebar")
            .unwrap()
            .renderer_id
            .clone()
            .unwrap();
        let sidebar_text = |state| {
            serde_json::to_value(
                host.call_panel_render(
                    &sidebar,
                    serde_json::json!({
                        "panel_id":"opencode_sidebar", "area":{"width":42,"height":40},
                        "mode":"insert", "scroll_offset":0, "state":state,
                    }),
                )
                .unwrap(),
            )
            .unwrap()
            .to_string()
        };
        let unknown = sidebar_text(serde_json::json!({}));
        assert!(!unknown.contains('$'));
        assert!(!unknown.contains("LSP"));
        assert!(!unknown.contains("Repository"));
        let reported = sidebar_text(serde_json::json!({
            "status":{
                "session_cost":0.125,
                "context":{"percent":42},
                "git":{
                    "root":"/work/fixture",
                    "head":{"kind":"branch","name":"fixture"},
                    "changes":{"unstaged":2,"paths":2},
                },
            },
            "mcp":{"servers":[{"name":"fixture-server","state":"needs_auth"}]},
            "plugins":{
                "todo":{"items":[{"content":"Verify fixture","status":"in_progress"}]},
            },
        }));
        for text in [
            "$0.1250 spent",
            "42% used",
            "fixture-server",
            "needs_auth",
            "Repository",
            "2 unstaged",
            "Verify fixture",
        ] {
            assert!(reported.contains(text), "missing {text}: {reported}");
        }
        assert!(!reported.contains("Changed files"));
        for (action, current, expected) in [
            ("opencode.mode-next", "regular", "build"),
            ("opencode.mode-next", "build", "plan"),
            ("opencode.mode-prev", "regular", "plan"),
            ("opencode.mode-prev", "plan", "build"),
        ] {
            let result = host
                .call_command(
                    action,
                    serde_json::json!({
                        "session_id":"fixture", "state":{"permission":{"current_mode":current}},
                    }),
                )
                .unwrap();
            let crate::lua::CommandResult::Ipc(request) = result else {
                panic!("not typed IPC: {result:?}")
            };
            assert_eq!(request["SetPermissionMode"]["mode"], expected);
            assert_eq!(request["SetPermissionMode"]["session_id"], "fixture");
        }
        let child = host
            .call_command(
                "opencode.child",
                serde_json::json!({
                    "session_id":"fixture", "state":{"runs":{"by_id":{
                        "a-stale":{"status":"succeeded"}, "b-live":{"status":"running"},
                    }}},
                }),
            )
            .unwrap();
        assert!(
            matches!(child, crate::lua::CommandResult::UiAction(ref action) if action == "agent.observe.b-live")
        );
        host.lua.load(r#"
            local render = require('opencode.tools').split_diff
            local result = {display={diff={{path='fixture.txt',hunks={{old_start=1,new_start=1,lines={
                {kind='remove',text='before'},{kind='add',text='after'},
            }}}}}}}
            assert(render({}, {width=120,result=result}) == nil)
            assert(render({}, {width=160,result={is_error=true}}) == nil)
            assert(render({}, {width=160}) == nil)
            local node = render({}, {width=121,result=result})
            assert(node.children[3].spans[1].text:find('- before',1,true))
            assert(node.children[3].spans[3].text:find('+ after',1,true))
            assert(node.children[3].spans[1].style == 'diff.del')
            assert(node.children[3].spans[3].style == 'diff.ins')
        "#).exec().unwrap();
        // Reload the same distributable sources, with no inspection adapter.
        assert!(load_plan(&plugins, dir.path()).problems.is_empty());
    }

    #[tokio::test]
    async fn opencode_acceptance_completion_and_mode_authority() {
        let dir = tempfile::tempdir().unwrap();
        opencode::copy_to(dir.path());
        let mut ui =
            crate::runtime::HeadlessUi::new(bundled(), &[], dir.path().to_path_buf(), (80, 24))
                .unwrap();
        ui.receive(serde_json::from_value(serde_json::json!({"AttachAccepted":{
            "session_id":"fixture", "permission_mode":"regular", "transcript":[], "is_input_owner":true,
        }})).unwrap()).await.unwrap();
        let tab = crate::keymap::KeyChord {
            key: "tab".into(),
            ctrl: false,
            alt: false,
            shift: false,
        };
        ui.press(&tab).await.unwrap();
        let modes = |ui: &crate::runtime::HeadlessUi| {
            ui.sent()
                .into_iter()
                .filter(|request| request.get("SetPermissionMode").is_some())
                .collect::<Vec<_>>()
        };
        assert_eq!(modes(&ui).len(), 1);
        assert_eq!(modes(&ui)[0]["SetPermissionMode"]["mode"], "build");
        assert!(ui.screen().unwrap().join("\n").contains("regular"));
        ui.paste("/mo").await.unwrap();
        ui.press(&tab).await.unwrap();
        assert_eq!(
            modes(&ui).len(),
            1,
            "completion must consume Tab before mode cycling"
        );
        assert!(ui.screen().unwrap().join("\n").contains("/mode"));
        ui.press(&crate::keymap::KeyChord {
            key: "u".into(),
            ctrl: true,
            alt: false,
            shift: false,
        })
        .await
        .unwrap();
        ui.press(&crate::keymap::KeyChord {
            key: "backtab".into(),
            ctrl: false,
            alt: false,
            shift: true,
        })
        .await
        .unwrap();
        assert_eq!(modes(&ui).len(), 2);
        assert_eq!(modes(&ui)[1]["SetPermissionMode"]["mode"], "plan");
        ui.receive(
            serde_json::from_value(serde_json::json!({"PermissionModeChanged":{
                "session_id":"fixture", "mode":"plan",
            }}))
            .unwrap(),
        )
        .await
        .unwrap();
        assert!(ui.screen().unwrap().join("\n").contains("plan"));
    }

    #[tokio::test]
    async fn opencode_acceptance_questions_plan_and_child_requests() {
        use serde_json::json;
        async fn event(ui: &mut crate::runtime::HeadlessUi, value: serde_json::Value) {
            ui.receive(serde_json::from_value(value).unwrap())
                .await
                .unwrap();
        }
        async fn key(ui: &mut crate::runtime::HeadlessUi, key: &str, ctrl: bool) {
            ui.press(&crate::keymap::KeyChord {
                key: key.into(),
                ctrl,
                alt: false,
                shift: false,
            })
            .await
            .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        opencode::copy_to(dir.path());
        let mut ui =
            crate::runtime::HeadlessUi::new(bundled(), &[], dir.path().to_path_buf(), (80, 24))
                .unwrap();
        event(&mut ui, json!({"AttachAccepted":{"session_id":"fixture","permission_mode":"regular","transcript":[],"is_input_owner":true}})).await;
        ui.paste("retained draft").await.unwrap();
        let question = json!({"Question":{"question":{"id":"q","session_id":"fixture","kind":"plugin",
            "title":"Choose fixture", "body":"A real question, not a tool permission",
            "options":[{"id":"yes","label":"Proceed"},{"id":"no","label":"Reject"}],"default":"no"}}});
        event(&mut ui, question.clone()).await;
        tokio::time::sleep(crate::state::KeyQuiet::GAP).await;
        key(&mut ui, "up", false).await;
        key(&mut ui, "enter", false).await;
        assert!(ui.sent().iter().any(|r| r["Answer"]["choice"] == "yes"));
        event(&mut ui, json!({"QuestionClosed":{"id":"q"}})).await;
        let mut second_question = question;
        second_question["Question"]["question"]["id"] = json!("q2");
        event(&mut ui, second_question).await;
        tokio::time::sleep(crate::state::KeyQuiet::GAP).await;
        key(&mut ui, "esc", false).await;
        assert!(ui.sent().iter().any(|r| r["Answer"]["choice"] == "no"));
        event(&mut ui, json!({"QuestionClosed":{"id":"q2"}})).await;
        assert!(ui.screen().unwrap().join("\n").contains("retained draft"));
        event(&mut ui, json!({"BatchApprovalRequested":{"session_id":"fixture","held_allow":[],"items":[{
            "approval_id":"plan","tool_name":"exit_plan","args":{"plan":"1. Verify the fixture"},"mode":"plan",
            "choices":[{"choice":"plan_regular","label":"Implement with approvals"},
                {"choice":"plan_keep","label":"Keep planning"}],"editable":"plan",
        }]}})).await;
        key(&mut ui, "s", false).await;
        assert!(
            !ui.sent()
                .iter()
                .any(|r| r.get("BatchApprovalResponse").is_some())
        );
        key(&mut ui, "y", false).await;
        let requests = ui.sent();
        let decision = &requests
            .iter()
            .find(|r| r.get("BatchApprovalResponse").is_some())
            .unwrap()["BatchApprovalResponse"]["decisions"]["plan"];
        assert_eq!(decision["choice"], "plan_regular");
        assert_eq!(decision["scope"], "once");
        assert_eq!(decision["approved"], true);
        event(
            &mut ui,
            json!({"BatchApprovalResolved":{"session_id":"fixture","approval_ids":["plan"]}}),
        )
        .await;
        let roster = |status| {
            json!({"RunList":{"runs":[{"run_id":"child-a","parent_session_id":"fixture",
            "agent":"explore","status":status,"message":null},
            {"run_id":"child-b","parent_session_id":"fixture","agent":"explore","status":status,"message":null}]}})
        };
        event(&mut ui, roster("running")).await;
        key(&mut ui, "x", true).await;
        key(&mut ui, "down", false).await;
        assert!(
            ui.sent()
                .iter()
                .any(|r| r["WatchChild"]["child_session_id"] == "child-a"
                    && r["WatchChild"]["parent_session_id"] == "fixture")
        );
        key(&mut ui, "tab", false).await;
        assert!(
            !ui.sent()
                .iter()
                .any(|r| r.get("SetPermissionMode").is_some())
        );
        key(&mut ui, "x", true).await;
        key(&mut ui, "up", false).await;
        let watches = ui
            .sent()
            .iter()
            .filter(|r| r.get("WatchChild").is_some())
            .count();
        event(&mut ui, roster("succeeded")).await;
        key(&mut ui, "x", true).await;
        key(&mut ui, "down", false).await;
        assert_eq!(
            ui.sent()
                .iter()
                .filter(|r| r.get("WatchChild").is_some())
                .count(),
            watches
        );
        assert!(
            !ui.sent()
                .iter()
                .any(|r| r.get("Attach").is_some() || r.get("Resume").is_some())
        );
        key(&mut ui, "x", true).await;
        key(&mut ui, "g", false).await;
        assert!(
            ui.sent()
                .iter()
                .any(|r| r["ListTurns"]["session_id"] == "fixture")
        );
    }

    #[test]
    fn documented_modular_starter_loads_in_ui() {
        let dir = scratch();
        for (path, source) in [
            (
                "init.lua",
                include_str!("../../../../tests/fixtures/starter/init.lua"),
            ),
            (
                "lua/config/options.lua",
                include_str!("../../../../tests/fixtures/starter/lua/config/options.lua"),
            ),
            (
                "lua/config/runtime.lua",
                include_str!("../../../../tests/fixtures/starter/lua/config/runtime.lua"),
            ),
            (
                "lua/plugins/git.lua",
                include_str!("../../../../tests/fixtures/starter/lua/plugins/git.lua"),
            ),
        ] {
            write(&dir, path, source);
        }
        let loaded = load_plan(&bundled(), &dir);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let names: Vec<&str> = loaded.plugins.iter().map(|p| p.name()).collect();
        assert!(names.contains(&"git"), "the spec names git: {names:?}");
        assert!(
            !names.contains(&"teams-ui"),
            "rb.opt.teams_ui.enabled: {names:?}"
        );
    }

    #[test]
    fn claude_code_acceptance_ui() {
        let dir = tempfile::tempdir().unwrap();
        claude_code::copy_to(dir.path());
        let plugins = bundled();
        let loaded = load_plan(&plugins, dir.path());
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        assert!(loaded.plugins.iter().any(|p| p.name() == "teams-ui"));
        let host = &loaded.host;
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("quiet-terminal")
        );
        assert!(!host.registries.dictation.lock().unwrap().config().enabled);
        let rects = host
            .registries
            .layouts
            .lock()
            .unwrap()
            .solve("quiet-terminal", ratatui::layout::Rect::new(0, 0, 80, 24))
            .unwrap();
        assert_eq!(rects["input"].height, 3);
        assert_eq!(rects["statusline"].height, 2);
        assert_eq!(rects["input"].bottom(), rects["statusline"].y);
        assert!(!rects.contains_key("quiet_activity"));
        let status = host.registries.statusline.lock().unwrap();
        assert_eq!(
            status.get_composition("quiet-footer").unwrap().left,
            ["permission_mode", "quiet_hints", "connection"]
        );
        drop(status);
        let renderer = host
            .registries
            .panels
            .lock()
            .unwrap()
            .get("statusline")
            .unwrap()
            .renderer_id
            .clone()
            .unwrap();
        let mut snapshot = crate::state::TuiSnapshot::default();
        snapshot.model.current = Some("acceptance-model".into());
        snapshot.runs.by_id.insert(
            "a".into(),
            serde_json::json!({
                "status":"running", "label":"Worker", "elapsed_ms":1200,
                "usage":{"input_tokens":10,"output_tokens":2}, "activity":"Reading"
            }),
        );
        snapshot.runs.by_id.insert(
            "z".into(),
            serde_json::json!({
                "status":"succeeded", "label":"MUST NOT APPEAR"
            }),
        );
        let render = |mode| {
            serde_json::to_value(
                host.call_panel_render(
                    &renderer,
                    serde_json::json!({"panel_id":"statusline", "area":{"width":80,"height":3},
                "mode":mode,"scroll_offset":0,"state":snapshot.to_json().unwrap()}),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let footer = render("insert");
        assert_eq!(footer["children"].as_array().unwrap().len(), 3);
        assert_eq!(
            footer["children"][2]["spans"][0]["text"],
            "▶ running · Worker · 1s · 12 tokens · Reading"
        );
        assert!(!footer.to_string().contains("MUST NOT APPEAR"));
        assert!(footer.to_string().contains("acceptance-model"));
        assert!(footer.to_string().contains("shift+tab modes"));
        assert_eq!(render("approval")["height"], 0);
        write(
            dir.path(),
            "lua/config/appearance.lua",
            "error('changed current config')",
        );
        assert!(rejects(&plugins, dir.path()));
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("quiet-terminal")
        );
        claude_code::copy_to(dir.path());
        assert!(load_plan(&plugins, dir.path()).problems.is_empty());
    }

    #[test]
    fn quiet_terminal_acceptance_ui() {
        let dir = tempfile::tempdir().unwrap();
        quiet_terminal::copy_to(dir.path());
        let plugins = bundled();
        let loaded = load_plan(&plugins, dir.path());
        assert!(
            loaded.problems.iter().all(|p| !p.error),
            "{:?}",
            loaded.problems
        );
        assert!(!loaded.plugins.iter().any(|p| p.name() == "teams-ui"));
        let host = &loaded.host;
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("quiet-terminal")
        );
        assert!(
            host.registries
                .layouts
                .lock()
                .unwrap()
                .get("quiet-terminal")
                .is_some()
        );
        assert!(!host.registries.dictation.lock().unwrap().config().enabled);
        let status = host.registries.statusline.lock().unwrap();
        let composition = status.get_composition("default").unwrap();
        assert_eq!(
            composition.left,
            ["permission_mode", "quiet_hints", "connection"]
        );
        assert!(composition.center.is_empty());
        assert!(composition.right.is_empty());
        let activity = status.get_composition("quiet-activity").unwrap();
        assert_eq!(activity.left, ["status"]);
        assert_eq!(activity.right, ["model"]);
        drop(status);
        let rects = host
            .registries
            .layouts
            .lock()
            .unwrap()
            .solve("quiet-terminal", ratatui::layout::Rect::new(0, 0, 80, 24))
            .unwrap();
        assert_eq!(rects["input"].height, 4);
        assert_eq!(rects["statusline"].height, 3);
        assert_eq!(rects["input"].bottom(), rects["statusline"].y);
        assert_eq!(rects["quiet_activity"].bottom(), rects["input"].y);
        assert_eq!(rects["statusline"].bottom(), 24);

        // Exercise the installed callbacks, native text/keymap/statusline APIs,
        // and the same serialized state shape used by the draw loop. No API mocks.
        use serde_json::json;
        let mut snapshot = crate::state::TuiSnapshot::default();
        snapshot.provider.current = Some("acceptance-provider".into());
        snapshot.model.current = Some("acceptance-model".into());
        snapshot
            .runs
            .by_id
            .insert("z".into(), json!({"status":"running", "label":"Zulu"}));
        snapshot.runs.by_id.insert(
            "a".into(),
            json!({"status":"running", "focus":"界界界界界界界界界界"}),
        );
        snapshot.runs.by_id.insert(
            "0".into(),
            json!({"status":"succeeded", "label":"MUST NOT APPEAR"}),
        );
        for (id, status) in [("failed", "failed"), ("cancelled", "cancelled")] {
            snapshot.runs.by_id.insert(
                id.into(),
                json!({"status":status, "label":"MUST NOT APPEAR"}),
            );
        }
        let render = |panel: &str, state: &crate::state::TuiSnapshot, width, height, mode| {
            let id = host
                .registries
                .panels
                .lock()
                .unwrap()
                .get(panel)
                .unwrap()
                .renderer_id
                .clone()
                .unwrap();
            serde_json::to_value(
                host.call_panel_render(
                    &id,
                    json!({
                        "panel_id": panel, "area": {"width":width, "height":height},
                        "mode":mode, "scroll_offset":0, "state":state.to_json().unwrap()
                    }),
                )
                .unwrap(),
            )
            .unwrap()
        };
        let footer = render("statusline", &snapshot, 80, 3, "insert");
        assert_eq!(footer["children"].as_array().unwrap().len(), 3);
        assert_eq!(
            footer["children"][1]["spans"][0]["text"],
            "▶ running · 界界界界界界界界界界"
        );
        assert_eq!(
            footer["children"][2]["spans"][0]["text"],
            "▶ running · Zulu"
        );
        assert!(!footer.to_string().contains("MUST NOT APPEAR"));
        let narrow = render("statusline", &snapshot, 17, 3, "insert");
        let text = narrow["children"][1]["spans"][0]["text"].as_str().unwrap();
        assert!(text.ends_with('…'), "{text}");
        assert!(text.contains('界'), "{text}");
        assert!(unicode_width::UnicodeWidthStr::width(text) <= 17);
        snapshot
            .runs
            .by_id
            .insert("b".into(), json!({"status":"running", "label":"Bravo"}));
        let overflow = render("statusline", &snapshot, 80, 3, "insert");
        assert_eq!(overflow["children"][1], footer["children"][1]);
        assert_eq!(
            overflow["children"][2]["spans"][0]["text"],
            "… 2 more running agents"
        );
        assert_eq!(
            render("statusline", &snapshot, 80, 1, "insert")["children"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        for panel in ["statusline", "quiet_activity"] {
            let blank = render(panel, &snapshot, 80, 3, "approval");
            assert_eq!(blank["kind"], "spacer");
            assert_eq!(blank["height"], 0);
        }
        snapshot
            .runs
            .by_id
            .retain(|_, run| run["status"] != "running");
        assert_eq!(
            render("statusline", &snapshot, 80, 3, "insert")["children"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        // Register a forwarding panel solely to invoke the installed welcome
        // function through the host's normal ctx conversion and node validation.
        host.lua.load("rb.ui.panel.register('acceptance_welcome', {render = function(ctx) return rb.ui.welcome.render(ctx) end})").exec().unwrap();
        let welcome = render("acceptance_welcome", &snapshot, 80, 6, "insert");
        assert_eq!(
            welcome["children"][1]["spans"][0]["text"],
            "acceptance-provider · acceptance-model"
        );
        let hints = welcome["children"][3]["spans"][0]["text"].as_str().unwrap();
        assert!(hints.contains("commands"), "{hints}");
        assert!(hints.contains("stop"), "{hints}");
        // The imported appearance helper runs against the final UI API. A
        // fresh load reimports its source.
        write(
            dir.path(),
            "lua/config/appearance.lua",
            "error('acceptance changed helper')",
        );
        assert!(rejects(&plugins, dir.path()));
        assert_eq!(
            host.registries.themes.lock().unwrap().active_id(),
            Some("quiet-terminal")
        );
        quiet_terminal::copy_to(dir.path());
        let fresh = load_plan(&plugins, dir.path());
        assert_eq!(
            fresh.host.registries.themes.lock().unwrap().active_id(),
            Some("quiet-terminal")
        );
    }

    #[test]
    fn mcp_options_validate_without_engine_side_effects() {
        let dir = scratch();
        let plugins = bundled();
        write(
            &dir,
            "init.lua",
            r#"
            rb.opt.mcp = {startup_timeout_ms=1, call_idle_timeout_ms=2,
                connect_wait_ms=0, name_cap=32, serve={tools={'read_file'}},
                servers={db={command='must not run'}}}
            -- Namespaces another VM owns are present and do nothing here.
            rb.on('turn.start', function() error('must not execute') end)
            rb.providers.register('x', { kind = 'openai' })
            rb.process.run({ 'false' })
        "#,
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        for patch in [
            "{name_cap=1}",
            "{servers={db={command='must not run', typo=true}}}",
            "{serve={tools={true}}}",
        ] {
            write(&dir, "init.lua", &format!("rb.opt.mcp = {patch}"));
            assert!(rejects(&plugins, &dir), "{patch}");
        }
    }

    #[test]
    fn chrome_modular_options_reach_consumers_and_reject_invalid_values() {
        let dir = scratch();
        let plugins = bundled();
        write(&dir, "init.lua", "");
        let baseline = load_plan(&plugins, &dir);
        assert_eq!(
            baseline
                .host
                .registries
                .options
                .lock()
                .unwrap()
                .autocomplete,
            AutocompleteOptions::default()
        );
        assert_eq!(
            baseline.host.registries.options.lock().unwrap().input,
            crate::input_layout::InputOptions::default()
        );
        write(
            &dir,
            "init.lua",
            r#"
            rb.opt.ui.autocomplete = { border='none', placement='below', max_rows=3,
                max_width=40, name_width=12, selection_marker='界 ',
                icons={ command='#' }, kinds={ skill='sk' },
                columns={ 'name', 'description' } }
            rb.opt.ui.input = { border='horizontal', prompt='界', footer_hints=false,
                footer_style='ui.input.prompt', frame={left='▌', bottom='▀'},
                padding={left=1, right=2}, states={ idle={ border='plain' },
                  plan={ prompt='»' } }, cursor={ insert='block', blink=false } }
        "#,
        );
        let loaded = load_plan(&plugins, &dir);
        let options = loaded.host.registries.options.lock().unwrap();
        assert_eq!(options.autocomplete.max_rows, 3);
        assert_eq!(options.autocomplete.border, "none");
        assert_eq!(options.autocomplete.icons["command"], "#");
        assert_eq!(
            options.autocomplete.icon("skill"),
            "◆",
            "an unset kind keeps its glyph"
        );
        assert_eq!(options.autocomplete.kind_label("skill"), "sk");
        assert_eq!(options.autocomplete.columns, ["name", "description"]);
        assert_eq!(
            options.autocomplete.active_columns(),
            ["name", "description"]
        );
        assert_eq!(options.input.prompt, "界");
        assert!(!options.input.footer_hints);
        assert_eq!(options.input.frame.left, "▌");
        assert_eq!(options.input.frame.right, "");
        assert_eq!(options.input.padding.left, 1);
        assert_eq!(options.input.padding.right, 2);
        assert_eq!(
            options
                .input
                .states
                .get("idle")
                .map(|s| s.border.as_deref()),
            Some(Some("plain"))
        );
        assert_eq!(
            options
                .input
                .states
                .get("plan")
                .map(|s| s.prompt.as_deref()),
            Some(Some("»"))
        );
        assert_eq!(
            options.input.cursor.insert,
            crate::terminal::CursorShape::Block
        );
        assert!(!options.input.cursor.blink);
        drop(options);
        for patch in [
            "autocomplete = { max_rows=0 }",
            "autocomplete = { max_rows=101 }",
            "autocomplete = { max_width=0 }",
            "autocomplete = { name_width=0 }",
            "autocomplete = { border='typo' }",
            "autocomplete = { placement='left' }",
            "autocomplete = { icons={ command=5 } }",
            "input = { border='hidden' }",
            "input = { footer_hints='no' }",
            "input = { padding={left=17} }",
            "input = { padding={top=-1} }",
            "input = { states={ busy={ border='dotted' } } }",
            "input = { cursor={ insert='caret' } }",
        ] {
            write(&dir, "init.lua", &format!("rb.opt.ui.{patch}"));
            assert!(rejects(&plugins, &dir), "{patch}");
        }
        // A string the spec cannot look into — an empty style, a two-glyph
        // edge, an unknown key — no longer stops the load: the file checks
        // types and the runtime folds the value defensively.
        for patch in [
            "input = { prompt='\\27' }",
            "input = { footer_style='' }",
            "input = { frame={left='ab'} }",
            "input = { frame={bottom='\\n'} }",
            "input = { frame={style=''} }",
            "input = { approval_hints=false }",
        ] {
            write(&dir, "init.lua", &format!("rb.opt.ui.{patch}"));
            assert!(!rejects(&plugins, &dir), "{patch}");
        }
    }

    #[test]
    fn a_required_tree_binds_helpers_and_skips_other_hosts() {
        let dir = scratch();
        write(&dir, "init.lua", "require('user.config')");
        write(
            &dir,
            "lua/user/config.lua",
            r#"
            local helper = require('user.helper')
            rb.opt.models = { provider = 'mock', default = 'mock/main', aliases = { small = { model = 'mock/small' } }, registry = { fetch = false } }
            rb.opt.transport = { max_retries = 0, stream_idle_timeout_secs = 17 }
            rb.opt.spawn = { max_depth = 1 }
            rb.opt.compaction = { enabled = false, model = rb.json.null }
            rb.opt.dirs = { add = { '/not-created-by-ui' } }
            rb.opt.inject = { max_wakes_per_hour = 0, wake_clients = {} }
            rb.opt.tools = { max_result_chars = 2000 }
            rb.opt.turn = { max_continuations = 0 }
            rb.opt.ui.mouse = { enabled = false }
            rb.opt.ui.statusline = { left = {}, right = {} }
            rb.opt.ui.panels = { default_hidden = {} }
            rb.opt.ui.dictation = { stt = { api = { model = 'custom' } } }
            rb.on('turn.start', function() error('wrong host') end)
            helper.setup()
        "#,
        );
        write(
            &dir,
            "lua/user/helper.lua",
            r#"
            return { setup = function()
                rb.ui.statusline.segment('modular-test', { render = function() return 'one' end })
            end }
        "#,
        );
        let plugins = bundled();
        let old = load_plan(&plugins, &dir);
        assert!(
            old.host
                .registries
                .statusline
                .lock()
                .unwrap()
                .get_composition("default")
                .unwrap()
                .left
                .is_empty()
        );
        assert_eq!(
            old.host
                .registries
                .dictation
                .lock()
                .unwrap()
                .config()
                .stt
                .api
                .as_ref()
                .unwrap()
                .model
                .as_deref(),
            Some("custom")
        );
        write(&dir, "lua/user/helper.lua", "error('changed dependency')");
        assert!(rejects(&plugins, &dir));
        assert!(
            old.host
                .registries
                .statusline
                .lock()
                .unwrap()
                .get_composition("default")
                .unwrap()
                .right
                .is_empty()
        );
        write(
            &dir,
            "lua/user/helper.lua",
            "return { setup = function() rb.ui.mouse.enable() end }",
        );
        let _fresh = load_plan(&plugins, &dir);
    }

    #[test]
    fn modular_permissions_are_validated_without_ui_side_effects() {
        let dir = scratch();
        let plugins = bundled();
        write(
            &dir,
            "init.lua",
            "rb.opt.permissions = {default_mode='auto', modes={auto={reviewer={timeout_ms=2000}}}}",
        );
        let old = load_plan(&plugins, &dir);
        assert!(
            old.host
                .lua
                .globals()
                .get::<mlua::Value>("default_permission_mode")
                .unwrap()
                .is_nil()
        );
        write(
            &dir,
            "init.lua",
            "rb.opt.permissions = {modes={auto={reviewer={timeout_ms=0}}}}",
        );
        assert!(rejects(&plugins, &dir));
        assert!(
            old.host
                .lua
                .globals()
                .get::<mlua::Value>("default_permission_mode")
                .unwrap()
                .is_nil()
        );
    }

    #[test]
    fn ui_timing_loads_clamped_and_rejects_bad_values() {
        let dir = scratch();
        let plugins = bundled();
        write(&dir, "init.lua", "");
        let baseline = load_plan(&plugins, &dir);
        assert_eq!(
            baseline.host.registries.options.lock().unwrap().timing,
            crate::lua::UiTiming::default()
        );
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.timing = { smooth_streaming = false, redraw_pace_ms = 16, cursor_blink_ms = 0, approval_quiet_ms = 600, cancel_double_press_ms = 1500 }",
        );
        let loaded = load_plan(&plugins, &dir);
        let timing = loaded.host.registries.options.lock().unwrap().timing;
        assert!(!timing.smooth_streaming);
        assert_eq!(timing.redraw_pace, std::time::Duration::from_millis(16));
        assert_eq!(timing.cursor_blink, None);
        assert_eq!(timing.approval_quiet, std::time::Duration::from_millis(600));
        assert_eq!(
            timing.cancel_double_press,
            std::time::Duration::from_millis(1500)
        );
        for patch in [
            "{ redraw_pace_ms = 0 }",
            "{ approval_quiet_ms = 0 }",
            "{ cursor_blink_ms = 10 }",
            "{ cancel_double_press_ms = 5 }",
            "{ typo = 1 }",
        ] {
            write(&dir, "init.lua", &format!("rb.opt.ui.timing = {patch}"));
            assert!(rejects(&plugins, &dir), "{patch}");
        }
    }

    #[test]
    fn the_spinner_clock_takes_its_pace_and_frames_from_the_surface() {
        let dir = scratch();
        let plugins = bundled();
        write(&dir, "init.lua", "");
        let baseline = load_plan(&plugins, &dir);
        let clock = baseline
            .host
            .registries
            .options
            .lock()
            .unwrap()
            .spinner
            .clone();
        assert_eq!(clock.interval(), std::time::Duration::from_millis(100));
        assert_eq!(clock.frames().len(), 10);
        assert!(clock.frames().contains(&clock.frame().to_string()));
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.spinner = { frames = { 'a', 'b' }, interval_ms = 250 }",
        );
        let loaded = load_plan(&plugins, &dir);
        let mut clock = loaded
            .host
            .registries
            .options
            .lock()
            .unwrap()
            .spinner
            .clone();
        assert_eq!(clock.interval(), std::time::Duration::from_millis(250));
        assert_eq!(clock.frames(), ["a", "b"]);
        // The interval clamps into the range the spec file declares, and no
        // frames (a parked function value, until a surface evaluates it)
        // leave what was there.
        clock.set_options(&[], 1);
        assert_eq!(clock.interval(), std::time::Duration::from_millis(16));
        assert_eq!(clock.frames(), ["a", "b"]);
    }

    #[test]
    fn ui_timing_from_options_clamps_what_skipped_validation() {
        let timing = crate::lua::UiTiming::from_options(&rb_schema::config_ui::UiTimingOptions {
            smooth_streaming: true,
            redraw_pace_ms: 0,
            cursor_blink_ms: 3,
            approval_quiet_ms: 0,
            cancel_double_press_ms: u32::MAX,
        });
        assert_eq!(timing.redraw_pace, std::time::Duration::from_millis(8));
        assert_eq!(
            timing.cursor_blink,
            Some(std::time::Duration::from_millis(100))
        );
        assert_eq!(timing.approval_quiet, std::time::Duration::from_millis(400));
        assert_eq!(
            timing.cancel_double_press,
            std::time::Duration::from_millis(10_000)
        );
    }

    #[test]
    fn prompt_options_validate_without_engine_effects() {
        let dir = scratch();
        let plugins = bundled();
        write(
            &dir,
            "init.lua",
            "rb.opt.prompt={owner={['core.base.communicating']='approved-owner'},remove={'core.agent'},use={},max_total_bytes=12}\nrb.opt.claims={['tool_replace:web_fetch']='approved-owner'}\nrb.opt.ui.mouse={enabled=false}",
        );
        let old = load_plan(&plugins, &dir);
        for patch in [
            "{remove=1}",
            "{owner={x=3}}",
            "{use={x=false}}",
            "{max_total_bytes=-1}",
        ] {
            write(&dir, "init.lua", &format!("rb.opt.prompt={patch}"));
            assert!(rejects(&plugins, &dir), "{patch}");
        }
        old.host.lua.load("assert(rb ~= nil)").exec().unwrap();
    }

    #[test]
    fn diagram_options_apply_to_the_client_and_its_prompt() {
        let dir = scratch();
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.diagrams = { mermaid = false, display = 'unicode', review = false }",
        );
        let loaded = load_plan(&bundled(), &dir);
        let mut cache = loaded.host.diagrams.lock().unwrap();
        cache.update(Some("Kitty".into()));
        assert!(!cache.caps.mermaid);
        assert!(!cache.caps.review);
        assert!(cache.caps.excalidraw);
        assert!(!cache.caps.scenes());
        assert_eq!(cache.caps.display, rb_schema::diagrams::Display::Unicode);
    }

    #[test]
    fn options_are_set_while_the_config_loads_not_from_a_callback_later() {
        let dir = scratch();
        let plugins = bundled();
        write(
            &dir,
            "init.lua",
            "rb.ui.command.register('later', { description = 'x', \
             run = function() rb.opt.ui.mouse = { enabled = false } end })",
        );
        let loaded = load_plan(&plugins, &dir);
        let error = loaded
            .host
            .lua
            .load("rb.opt.ui.mouse = { enabled = false }")
            .exec()
            .unwrap_err()
            .to_string();
        assert!(error.contains("applied by now"), "{error}");
    }

    #[test]
    fn the_removed_calls_are_errors_that_name_their_replacement() {
        let dir = scratch();
        let plugins = bundled();
        for (call, replacement) in [
            ("rb.plugin.disable('themes')", "enabled = false"),
            (
                "rb.plugin.configure('ui', { typo = true })",
                "opts = { ... }",
            ),
            ("rb.config.on('ui', function() end)", "top level"),
            ("rb.opt.plugins = {}", "rb.plugins.setup"),
        ] {
            write(&dir, "init.lua", call);
            let loaded = load(&UiLoadPlan::local(&plugins, &dir)).unwrap();
            let found = loaded
                .problems
                .iter()
                .find(|p| p.error && p.message.contains(replacement))
                .unwrap_or_else(|| panic!("{call}: {:?}", loaded.problems));
            assert!(found.file.is_some(), "{found:?}");
        }
    }

    #[test]
    fn surface_options_apply_warn_and_read_into_rust() {
        let dir = scratch();
        let plugins = bundled();
        write(&dir, "init.lua", "rb.opt.ui.spinner = { interval_ms = 42 }");
        let loaded = load_plan(&plugins, &dir);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        // The read a consumer makes: its own serde struct of the surface.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Spinner {
            frames: Vec<String>,
            interval_ms: u32,
        }
        let spinner: Spinner =
            serde_json::from_value(loaded.host.options.effective()["ui.spinner"].clone()).unwrap();
        assert_eq!(spinner.interval_ms, 42);
        assert_eq!(spinner.frames.len(), 10);
        // A key the schema does not declare is a warning that names it, and
        // the load goes on.
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.spinner = { typo = 1, interval_ms = 50 }",
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(
            loaded.problems.iter().all(|p| !p.error),
            "{:?}",
            loaded.problems
        );
        let warning = loaded
            .problems
            .iter()
            .find(|p| !p.error)
            .expect("a warning");
        assert!(warning.message.contains("ui.spinner.typo"), "{warning:?}");
        assert!(
            warning
                .file
                .as_deref()
                .is_some_and(|f| f.ends_with("init.lua:1")),
            "{warning:?}"
        );
        // A value of the wrong type rejects the config, naming the path.
        for patch in [
            "rb.opt.ui.spinner = { interval_ms = 'soon' }",
            "rb.opt.ui.spinner = 5",
        ] {
            write(&dir, "init.lua", patch);
            assert!(rejects(&plugins, &dir), "{patch}");
        }
    }

    #[test]
    fn a_long_picker_prompt_is_cut_and_a_function_is_left_for_the_open() {
        let plugins = bundled();
        let dir = scratch();
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.picker = { prompt = 'a prompt of nine' }",
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(
            loaded.problems.iter().all(|p| !p.error),
            "{:?}",
            loaded.problems
        );
        assert_eq!(
            loaded.host.registries.options.lock().unwrap().picker.prompt,
            "a prompt"
        );
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.picker = { prompt = function() return '> ' end }",
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(
            loaded.problems.iter().all(|p| !p.error),
            "{:?}",
            loaded.problems
        );
        let options = loaded.host.registries.options.lock().unwrap();
        assert!(!options.picker.prompt.starts_with("function:"));
        // A per-picker prompt is cut the same way, over the shared one.
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.picker = { prompts = { model = 'a prompt of nine' } }",
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(
            loaded.problems.iter().all(|p| !p.error),
            "{:?}",
            loaded.problems
        );
        let options = loaded.host.registries.options.lock().unwrap();
        assert_eq!(
            options.picker.prompts.get("model").map(String::as_str),
            Some("a prompt")
        );
    }

    #[test]
    fn a_function_option_value_survives_the_load() {
        let dir = scratch();
        let plugins = bundled();
        write(
            &dir,
            "init.lua",
            "rb.opt.ui.spinner = { frames = function() return { 'x' } end }",
        );
        let loaded = load_plan(&plugins, &dir);
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        let effective = loaded.host.options.effective();
        let marker = effective["ui.spinner"]["frames"]
            .as_str()
            .expect("the parked marker");
        assert!(marker.starts_with("function:"), "{marker}");
        loaded
            .host
            .lua
            .load("assert(type(rb.opt.ui.spinner.frames) == 'function')")
            .exec()
            .unwrap();
        let interval: u32 =
            serde_json::from_value(effective["ui.spinner"]["interval_ms"].clone()).unwrap();
        assert_eq!(interval, 100, "the rest keeps its default");
    }

    #[test]
    fn modular_dictation_preserves_api_siblings_and_expands_paths() {
        let dir = scratch();
        write(
            &dir,
            "init.lua",
            r#"
            rb.opt.ui.dictation = { stt = { api = {
                base_url = 'http://localhost/transcribe',
                api_key_env = 'TEST_TRANSCRIPTION_KEY',
                model = 'previous',
            } } }
            rb.opt.ui.dictation = { stt = {
                api = { model = 'custom' },
                whisper_cpp = { binary = '~/bin/whisper', model = '~/models/voice.bin' },
            } }
        "#,
        );
        let plugins = bundled();
        let loaded = load_plan(&plugins, &dir);
        let registry = loaded.host.registries.dictation.lock().unwrap();
        let stt = &registry.config().stt;
        let api = stt.api.as_ref().unwrap();
        assert_eq!(api.model.as_deref(), Some("custom"));
        assert_eq!(api.base_url.as_deref(), Some("http://localhost/transcribe"));
        assert_eq!(api.api_key_env.as_deref(), Some("TEST_TRANSCRIPTION_KEY"));
        assert_eq!(
            stt.whisper_cpp.binary,
            Some(crate::dictation::config::expand_tilde(Path::new(
                "~/bin/whisper"
            )))
        );
        assert_eq!(
            stt.whisper_cpp.model,
            Some(crate::dictation::config::expand_tilde(Path::new(
                "~/models/voice.bin"
            )))
        );
    }
}
