//! `UiLuaHost`: the UI Lua VM and the calls the runtime makes into it.

use super::*;

/// What the Lua question card said it drew.
#[derive(Clone, Debug)]
pub enum QuestionCardDraw {
    /// The node it paints at (a float). Boxed: the node dwarfs the other
    /// variants, and the card draws one at a time.
    Node(Box<RenderNode>),
    /// Nothing, on purpose.
    Nothing,
    /// It could not draw: the minimal Rust card takes over.
    Failed,
}

/// The question driver's entry points, compiled once and held in the
/// registry: a frame calls them without loading a chunk.
struct QuestionFns {
    render: mlua::RegistryKey,
    key: mlua::RegistryKey,
    hide: mlua::RegistryKey,
    rev: mlua::RegistryKey,
}

/// What a drawn question card was drawn from: the question, the screen
/// facts, the card's own revision in Lua (`_rev`), and what any card
/// depends on besides: the highlights, the options and the hooks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct QuestionCardKey {
    vm: u64,
    ctx: u64,
    rev: u64,
    highlights: u64,
    options: u64,
    hooks: u64,
}

/// The question card's entry points and the last card it drew.
#[derive(Default)]
pub(super) struct QuestionCardCache {
    fns: Option<QuestionFns>,
    drawn: Option<(QuestionCardKey, QuestionCardDraw)>,
    renders: u64,
}

fn json_hash(value: &serde_json::Value) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(value.to_string().as_bytes());
    hasher.finish()
}

fn layout_measure_state(snapshot: &TuiSnapshot, width: u16, input_rows: u16) -> serde_json::Value {
    let bounded = |text: &str| text.chars().take(256).collect::<String>();
    let stream = &snapshot.transcript.streaming;
    let conversation_empty = snapshot.transcript.messages.is_empty()
        && stream.text.is_empty()
        && stream.thinking.is_empty()
        && stream.tool_uses.is_empty()
        && stream.pending_tools.is_empty()
        && !stream.waiting
        && !stream.tools_executing
        && !stream.compacting
        && snapshot.runs.active_count == 0
        && snapshot.approval.batch.is_empty()
        && snapshot.queue.is_empty()
        && snapshot.queued_messages.is_empty()
        && snapshot.observation.is_none();
    serde_json::json!({
        "conversation_empty": conversation_empty,
        "observation": snapshot.observation.is_some(),
        "runs": { "active_count": snapshot.runs.active_count },
        "status": {
            "mode": bounded(&snapshot.status.mode),
            "model": bounded(&snapshot.status.model),
            "provider": bounded(&snapshot.status.provider),
        },
        "ui": { "approval_count": snapshot.approval.batch.len() },
        "area": { "width": width },
        "input": { "visual_rows": input_rows },
    })
}

pub struct UiLuaHost {
    pub(crate) diagrams: std::sync::Arc<Mutex<crate::runtime::diagrams::Cache>>,
    /// The VM. `lua` is the same VM, kept as a field because the host's own
    /// code and its tests read it often.
    pub(super) vm: rb_lua::Vm,
    pub(super) lua: Lua,
    pub registries: UiRegistries,
    /// `rb.opt`: the options the files and plugins set while the UI loads.
    pub(super) options: rb_lua::config::LiveOptions,
    /// The `rb.opt` patches the files wrote so far, each with whether the
    /// project's local file wrote it. The layer being loaded says that, not
    /// the name of the file a required module came from.
    pub(super) patch_log: Mutex<Vec<(bool, rb_schema::config::ConfigPatch)>>,
    /// The warnings the assignments made so far (a key a surface's schema
    /// does not declare), carried to the load's problems.
    pub(super) option_warnings: Mutex<Vec<rb_lua::config::ConfigWarning>>,
    pub(super) budget: UiLuaBudget,
    /// The Lua table built from the last snapshot JSON, with that snapshot's
    /// generation.
    snapshot_value: Mutex<Option<(u64, Value)>>,
    layout_viewport: Mutex<(u16, u16)>,
    /// The layout measures: a sandbox VM per source and the memo of results
    /// (`lua/measure.rs`). A UI reload builds a new host, so both start
    /// empty with it.
    pub(super) measures: Mutex<MeasureCache>,
    /// The `autocomplete` surface's row-hook probe: the hook generation it
    /// last answered at and its answer. The probe walks every hook, so it
    /// is made once per generation (`ac_surface.rs`).
    pub(super) ac_probe: Mutex<(u64, bool)>,
    /// The approval card's drawn rows and the frame's vm (`approval_surface.rs`).
    pub(super) approval_cards: Mutex<super::approval_surface::ApprovalCardCache>,
    /// The question card's entry points and its last drawn card.
    question_card: Mutex<QuestionCardCache>,
}

impl UiLuaHost {
    pub(crate) fn refresh_diagrams(&self) {
        if let Err(err) = self
            .lua
            .load(
                r#"
            rb.ui.markdown.clear_cache()
            require("rb.ui.panels.transcript").invalidate_presentation()
        "#,
            )
            .exec()
        {
            tracing::debug!(%err,"diagram reflow");
        }
    }
}

impl UiLuaHost {
    /// Create a new UiLuaHost and register all rb.ui.* API namespaces.
    pub fn new() -> Result<Self> {
        let vm = rb_lua::Vm::new(rb_lua::VmOptions::default()).map_err(lua_err)?;
        let lua = vm.lua().clone();
        let registries = UiRegistries::default();
        let budget = UiLuaBudget::default();
        // One budget in two places: the host reads its ceilings, the surface
        // hook wrapper (outside the host's module) reads the same Arc.
        *registries.budget.lock().unwrap_or_else(|e| e.into_inner()) = budget.clone();
        rb_lua::base::install(&lua).map_err(lua_err)?;
        register_rb_ui_api(&lua, &registries).map_err(lua_err)?;
        crate::lua::api_docs::register(&lua).map_err(lua_err)?;
        super::defer::install(&lua, &registries.deferred, &registries).map_err(lua_err)?;
        let options = super::config::install_options(&lua).map_err(lua_err)?;
        super::config::install_inert(&lua).map_err(lua_err)?;
        vm.add_feature("ui");
        // `rb.dictation` is installed above, so `rb.has("dictation")` is true.
        vm.add_feature("dictation");
        rb_lua::lazy::install(&lua).map_err(lua_err)?;
        let diagrams = std::sync::Arc::new(Mutex::new(crate::runtime::diagrams::Cache::default()));
        lua.set_app_data(diagrams.clone());
        Ok(Self {
            diagrams,
            vm,
            lua,
            registries,
            options,
            patch_log: Mutex::new(Vec::new()),
            option_warnings: Mutex::new(Vec::new()),
            budget,
            snapshot_value: Mutex::new(None),
            layout_viewport: Mutex::new((0, 0)),
            measures: Mutex::new(MeasureCache::default()),
            ac_probe: Mutex::new((0, false)),
            approval_cards: Mutex::default(),
            question_card: Mutex::default(),
        })
    }

    /// The API descriptors of this VM, for `rustbucket types`.
    pub fn api_docs(&self) -> Result<Vec<rb_lua::doc::ApiDoc>> {
        rb_lua::doc::collect(&self.lua).map_err(lua_err)
    }

    /// Move the `rb.opt` patches written since the last call into the log,
    /// tagged with the layer that wrote them, and their warnings with them.
    pub(super) fn log_patches(&self, local: bool) {
        let taken = self.options.take();
        self.patch_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(taken.patches.into_iter().map(|p| (local, p)));
        self.option_warnings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(taken.warnings);
    }

    /// The VM, for tests that put a marker in it or read one back.
    #[cfg(test)]
    pub(crate) fn raw(&self) -> &Lua {
        &self.lua
    }

    /// The options plugin `name` holds, as its setup function saw them, when
    /// the plugin is loaded in this VM.
    pub fn plugin_opts(&self, name: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
        rb_lua::plugin_api::PluginApi::of(&self.lua).opts(name)
    }

    pub fn with_budget(mut self, budget: UiLuaBudget) -> Self {
        self.write_budget(budget);
        self
    }

    #[cfg(test)]
    pub(crate) fn set_budget(&mut self, budget: UiLuaBudget) {
        self.write_budget(budget);
    }

    /// Set the budgets in the host and the shared copy the surface hook
    /// wrapper reads, so both stay one value.
    fn write_budget(&mut self, budget: UiLuaBudget) {
        *self
            .registries
            .budget
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = budget.clone();
        self.budget = budget;
    }

    /// Shorten the deadline of config and the stdlib load.
    #[cfg(test)]
    pub(super) fn with_load_budget(mut self, load: std::time::Duration) -> Self {
        let budgets = rb_lua::Budgets {
            load,
            ..self.vm.budgets()
        };
        self.vm.set_budgets(budgets);
        self
    }

    /// Execute an explicit test chunk with the host's registration and load budget.
    #[cfg(test)]
    pub(crate) fn run_test_file(&self, resolved: &Path) -> Result<()> {
        let source = std::fs::read_to_string(resolved)
            .map_err(|e| anyhow!("reading user config {:?}: {e}", resolved))?;
        let name = resolved.to_string_lossy().to_string();
        // The user's own file: its registrations count as the user's, and a
        // runaway loop in it fails the load and does not hang the start.
        let _window = self.vm.open_registration(rb_lua::Owner::User);
        let root = rb_lua::Root::new(rb_lua::Owner::User, name.clone());
        let budget = self.vm.budgets().load;
        self.vm
            .with_root(root, || self.vm.run_chunk(&name, &source, budget))
            .map_err(|e| anyhow!("{name}: {e}"))
    }

    /// The segments plugins inserted into status line compositions that do not
    /// show, or do not show where they asked (plugins 15.3).
    pub fn statusline_problems(&self) -> Vec<StatuslineProblem> {
        self.registries
            .statusline
            .lock()
            .map(|registry| registry.problems())
            .unwrap_or_default()
    }

    /// What the loader finds out once every file has had its say: the one step
    /// that sees the claimants of every registry settled. It reports
    ///
    /// - a mode left without a key that quits or cancels,
    /// - statusline inserts into compositions a file replaced afterwards,
    /// - one warning per claimant that lost a key, command, action, panel,
    ///   theme or segment to a claimant of higher rank. A bundled default a
    ///   stronger claimant took is listed in `/keys` and not warned about.
    pub fn freeze(&self) -> Vec<UiLoadProblem> {
        let warn = |plugin: Option<&str>, message: String| UiLoadProblem {
            plugin: plugin.map(str::to_string),
            file: None,
            message,
            error: false,
        };
        let mut out = Vec::new();
        out.extend(self.exit_binding_warning().map(|m| warn(None, m)));
        for found in self.statusline_problems() {
            let owner = rb_lua::Owner::from_key(&found.owner);
            out.push(warn(owner.plugin(), found.message()));
        }
        let held = self
            .registries
            .keymaps
            .lock()
            .map(|keymaps| keymaps.ctrl_c_held_by_plugins())
            .unwrap_or_default();
        for (mode, owner) in held {
            out.push(warn(
                owner.plugin_name(),
                format!(
                    "keymap: {} binds Ctrl+C in {mode} mode. That is the key that leaves; \
                     if nothing else there quits or cancels, Ctrl+C still runs \
                     input.clear_or_cancel over the plugin's binding. Only your own init.lua \
                     can take Ctrl+C for good",
                    owner.key()
                ),
            ));
        }
        let mut shadowed = self
            .registries
            .keymaps
            .lock()
            .map(|keymaps| keymaps.shadowed())
            .unwrap_or_default();
        shadowed.extend(
            self.registries
                .claims
                .lock()
                .map(|claims| claims.shadowed())
                .unwrap_or_default(),
        );
        out.extend(shadowed.iter().map(|s| warn(None, s.message())));
        out
    }

    /// The warning for a config that left a mode without a key that quits or
    /// cancels, or `None`. Ctrl+C still runs `input.clear_or_cancel` in such a
    /// mode, so the user is not locked in, but the config meant to say so.
    pub fn exit_binding_warning(&self) -> Option<String> {
        let ctrl_c = crate::keymap::KeyChord {
            key: "c".to_string(),
            ctrl: true,
            alt: false,
            shift: false,
        };
        let keymaps = self.registries.keymaps.lock().unwrap();
        let missing = keymaps.modes_without_exit(crate::keymap::EXIT_MODES);
        if missing.is_empty() {
            return None;
        }
        // What Ctrl+C does in each: the fallback, or what the config bound.
        let notes: Vec<String> = missing
            .iter()
            .filter_map(|mode| {
                if !keymaps.bound_by_the_user(mode, &ctrl_c) {
                    return None;
                }
                let action = keymaps.bound_action(mode, &ctrl_c)?;
                let name = serde_json::to_value(action)
                    .ok()
                    .and_then(|v| v.get("type").and_then(|t| t.as_str().map(str::to_string)))
                    .unwrap_or_else(|| "another action".to_string());
                Some(format!(
                    "Ctrl+C is bound to {name} in {mode} mode and does not leave there"
                ))
            })
            .collect();
        let mut text = format!(
            "keymap: no key quits or cancels in {} mode{}.",
            missing.join(", "),
            if missing.len() == 1 { "" } else { "s" },
        );
        if notes.is_empty() {
            text.push_str(" Ctrl+C still runs input.clear_or_cancel there.");
        } else {
            text.push_str(&format!(
                " {}. Elsewhere Ctrl+C still runs input.clear_or_cancel.",
                notes.join("; ")
            ));
        }
        text.push_str(&format!(
            " To choose the key, bind quit on another key, for example \
             rb.ui.keymap.set(\"{}\", \"<C-q>\", \"quit\"). \
             The actions that count are quit, cancel_or_exit and input.clear_or_cancel",
            missing[0],
        ));
        Some(text)
    }

    /// Drop what refers to something that does not exist: a layout naming a
    /// panel nobody registered, a panel, renderer or statusline segment whose
    /// callback is missing. Each is one error, so a build always succeeds and
    /// says what it left out.
    pub(super) fn repair_registries(&self) -> Vec<String> {
        let mut out = Vec::new();
        let callbacks = self.registries.callbacks.lock().unwrap();
        {
            let mut panels = self.registries.panels.lock().unwrap();
            let mut layouts = self.registries.layouts.lock().unwrap();
            let bad: Vec<(String, String)> = layouts
                .entries()
                .filter_map(|spec| {
                    check_layout_panels(&spec.root, &panels, spec.id.as_str())
                        .err()
                        .map(|e| (spec.id.clone(), e.to_string()))
                })
                .collect();
            for (id, why) in bad {
                layouts.remove(&id);
                out.push(format!("layout {id} is left out: {why}"));
            }
            let bad: Vec<(String, String)> = panels
                .panels()
                .filter_map(|spec| {
                    let cb = spec.renderer_id.as_ref()?;
                    (!callbacks.contains(cb)).then(|| (spec.id.clone(), cb.clone()))
                })
                .collect();
            for (id, cb) in bad {
                panels.remove(&id);
                out.push(format!("panel {id} is left out: missing callback '{cb}'"));
            }
        }
        {
            let mut renderers = self.registries.renderers.lock().unwrap();
            let bad: Vec<(String, String)> = renderers
                .renderers()
                .filter_map(|spec| {
                    let cb = spec.callback_id.as_ref()?;
                    (!callbacks.contains(cb)).then(|| (spec.id.clone(), cb.clone()))
                })
                .collect();
            for (id, cb) in bad {
                renderers.disable(&id);
                out.push(format!(
                    "renderer {id} is left out: missing callback '{cb}'"
                ));
            }
        }
        {
            let mut sl = self.registries.statusline.lock().unwrap();
            let bad: Vec<String> = sl
                .segments
                .iter()
                .filter(|(_, seg)| !callbacks.contains(&seg.callback_id))
                .map(|(id, _)| id.clone())
                .collect();
            for id in bad {
                sl.segments.remove(&id);
                out.push(format!(
                    "statusline segment {id} is left out: missing callback"
                ));
            }
        }
        {
            let mut surfaces = self.registries.surfaces.lock().unwrap();
            out.extend(surfaces.repair(&callbacks));
        }
        out
    }

    /// Validate that all cross-registry references are satisfied.
    pub fn validate_registries(&self) -> Result<()> {
        let panels = self.registries.panels.lock().unwrap();
        let actions = self.registries.actions.lock().unwrap();
        let callbacks = self.registries.callbacks.lock().unwrap();

        // Check layout → panel references.
        let layouts = self.registries.layouts.lock().unwrap();
        for spec in layouts.entries() {
            check_layout_panels(&spec.root, &panels, spec.id.as_str())?;
        }
        drop(layouts);

        // Check keymap → action references.
        let keymaps = self.registries.keymaps.lock().unwrap();
        for binding in keymaps.bindings() {
            validate_action_ref(&binding.action, &actions)?;
        }
        drop(keymaps);

        // Check callback IDs in panels, renderers, statusline, and layouts.
        let panel_reg = &panels;
        for spec in panel_reg.panels() {
            if let Some(cb_id) = &spec.renderer_id
                && !callbacks.contains(cb_id)
            {
                return Err(anyhow!(
                    "panel '{}' references missing callback '{}'",
                    spec.id,
                    cb_id
                ));
            }
        }
        drop(panels);

        let renderers = self.registries.renderers.lock().unwrap();
        for spec in renderers.renderers() {
            if let Some(cb_id) = &spec.callback_id
                && !callbacks.contains(cb_id)
            {
                return Err(anyhow!(
                    "renderer '{}' references missing callback '{}'",
                    spec.id,
                    cb_id
                ));
            }
        }
        drop(renderers);

        let sl = self.registries.statusline.lock().unwrap();
        for (seg_id, seg) in &sl.segments {
            if !callbacks.contains(&seg.callback_id) {
                return Err(anyhow!(
                    "statusline segment '{}' references missing callback '{}'",
                    seg_id,
                    seg.callback_id
                ));
            }
        }
        drop(sl);

        drop(callbacks);
        drop(actions);

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Bounded callback wrappers
    // -----------------------------------------------------------------------

    /// Measure in a sandbox: no host APIs, captured mutable state, filesystem,
    /// or cached render tables can be reached by the callback, and nothing a
    /// call writes survives it. One sandbox VM serves one source and the
    /// last result per `(source, width, state)` is memoized, so unchanged
    /// inputs never reach Lua at all. See `lua/measure.rs`.
    pub fn call_layout_measure(
        &self,
        source: &str,
        snapshot: &TuiSnapshot,
        width: u16,
        input_rows: u16,
        frame_rows: u16,
        frame_deadline: Instant,
    ) -> Result<u16> {
        let deadline = frame_deadline.min(
            Instant::now()
                + std::time::Duration::from_millis(self.budget.layout_predicate_ms.min(25)),
        );
        if Instant::now() >= deadline {
            return Err(anyhow!("layout measurement preparation exceeded deadline"));
        }
        // Deliberately constant-size: never serialize the session/transcript,
        // run records, tool arguments, or other unbounded collections here.
        let mut state = self.layout_state(snapshot, width, input_rows);
        state["input"]["frame_rows"] = serde_json::json!(frame_rows);
        self.measures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .measure(source, state, width, deadline)
    }

    /// A test hook for the measure cache: `(sandbox VMs built, measures that
    /// left the memo to run)`. Unchanged inputs move neither.
    #[cfg(test)]
    pub(crate) fn measure_invocations(&self) -> (u64, u64) {
        self.measures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invocations()
    }

    pub(crate) fn set_layout_viewport(&self, width: u16, height: u16) {
        *self.layout_viewport.lock().unwrap() = (width, height);
    }

    fn layout_state(
        &self,
        snapshot: &TuiSnapshot,
        width: u16,
        input_rows: u16,
    ) -> serde_json::Value {
        let mut state = layout_measure_state(snapshot, width, input_rows);
        let (width, height) = *self.layout_viewport.lock().unwrap();
        state["viewport"] = serde_json::json!({ "width": width, "height": height });
        state
    }

    /// Container predicates only receive constant-size presentation facts.
    pub fn call_layout_container_predicate(
        &self,
        callback_id: &str,
        snapshot: &TuiSnapshot,
    ) -> Result<bool> {
        self.call_layout_predicate_with(callback_id, || {
            json_to_lua_value(&self.lua, &self.layout_state(snapshot, 0, 0))
        })
    }

    /// Call a layout `when` predicate callback.
    pub fn call_layout_predicate(&self, callback_id: &str, snapshot: &TuiSnapshot) -> Result<bool> {
        self.call_layout_predicate_with(callback_id, || snapshot_to_lua_value(&self.lua, snapshot))
    }

    pub(super) fn call_layout_predicate_with(
        &self,
        callback_id: &str,
        snapshot: impl FnOnce() -> mlua::Result<Value>,
    ) -> Result<bool> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.layout_predicate_ms);
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        // A fixed-arity Lua function with no parameters discards its argument.
        // Avoid building the entire history for predicates that only read plugin
        // state. Snapshot consumers retain their private, current state tables.
        let info = func.info();
        let snap_val = if info.what == "Lua" && info.num_params == 0 && !info.is_vararg {
            Value::Nil
        } else {
            snapshot()?
        };
        let result = with_deadline(&self.lua, deadline, || func.call::<bool>(snap_val))
            .map_err(|e| anyhow!("layout predicate '{}': {e}", callback_id))?;
        Ok(result)
    }

    /// Call a Lua renderer (for content blocks).
    pub fn call_renderer(
        &self,
        callback_id: &str,
        block: serde_json::Value,
        ctx: serde_json::Value,
    ) -> Result<RenderNode> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.transcript_block_ms);
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        let block_val = json_to_lua_value(&self.lua, &block)?;
        let ctx_val = json_to_lua_value(&self.lua, &ctx)?;
        let raw: Value = with_deadline(&self.lua, deadline, || {
            func.call::<Value>((block_val, ctx_val))
        })
        .map_err(|e| anyhow!("renderer '{}': {e}", callback_id))?;
        let node = render_node_from_lua_value(raw)?;
        let budget = RenderBudget {
            max_text_bytes: self.budget.max_render_bytes,
            ..Default::default()
        };
        validate_render_tree(&node, &budget)
            .map_err(|e| anyhow!("renderer '{}' output: {e}", callback_id))?;
        Ok(node)
    }

    /// Convert a JSON value to a Lua value once, so the result can be reused
    /// across many callback invocations within a frame. `mlua` tables are
    /// reference values, so cloning the returned `Value` shares one underlying
    /// table rather than rebuilding it — the draw path converts the (large)
    /// snapshot and diagnostics once per frame and hands the same tables to
    /// every panel's `ctx`.
    pub fn json_to_value(&self, value: &serde_json::Value) -> Result<Value> {
        json_to_lua_value(&self.lua, value).map_err(lua_err)
    }

    /// The Lua table for a serialized snapshot, which the caller must have
    /// refreshed with `serialized()`.
    ///
    /// The table built for the same generation is reused outright, so frames
    /// where nothing changed (typing, scrolling) skip the conversion. When
    /// only part of the snapshot changed, as on every streamed chunk, the
    /// parts that compare equal to the previous serialization keep their old
    /// Lua tables and only the rest is converted, so a long transcript is not
    /// rebuilt for each chunk. Panels share the table by reference already, so
    /// one that writes to `ctx.state` leaks the write into later frames until
    /// that part of the snapshot changes. None of the stdlib panels do.
    ///
    /// `spinner` is the frame that shows now; with the snapshot's scroll
    /// share it is patched into the table on every call (see
    /// [`patch_frame_fields`]), which is why those fields stay out of the
    /// serialization.
    pub fn snapshot_to_value(&self, snapshot: &CachedSnapshot, spinner: &str) -> Result<Value> {
        let generation = snapshot.generation();
        let json = snapshot
            .json()
            .ok_or_else(|| anyhow!("snapshot was not serialized before conversion"))?;
        let mut slot = self
            .snapshot_value
            .lock()
            .map_err(|e| anyhow!("snapshot cache poisoned: {e}"))?;
        if let Some((cached, table)) = slot.as_ref()
            && *cached == generation
        {
            if patch_frame_fields(&self.lua, table, spinner, snapshot.scroll_pct)
                .map_err(lua_err)?
            {
                bump_state_rev(table).map_err(lua_err)?;
            }
            return Ok(table.clone());
        }
        let table = match (slot.as_ref(), snapshot.previous()) {
            (Some((cached, Value::Table(old))), Some(previous))
                if *cached == previous.generation =>
            {
                let kept = [("transcript.messages", previous.messages_kept)];
                convert_reusing(&self.lua, json, previous.json, old, 2, &kept, "")
                    .map_err(lua_err)?
            }
            _ => json_to_lua_value(&self.lua, json).map_err(lua_err)?,
        };
        // The fresh table gets the frame fields and its identity stamp: the
        // `id`/`_rev` pair the surface caches hash instead of walking the
        // transcript, and the public shape version `v`.
        patch_frame_fields(&self.lua, &table, spinner, snapshot.scroll_pct).map_err(lua_err)?;
        stamp_state(&table).map_err(lua_err)?;
        *slot = Some((generation, table.clone()));
        Ok(table)
    }

    /// Call a panel render callback with a fully self-contained `ctx` (which
    /// includes `state`/`diagnostics`). Used by tests and any caller that has a
    /// single ctx already assembled.
    pub fn call_panel_render(
        &self,
        callback_id: &str,
        ctx: serde_json::Value,
    ) -> Result<RenderNode> {
        let panel_id = ctx
            .get("panel_id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        let ctx_val = json_to_lua_value(&self.lua, &ctx)?;
        self.run_panel_callback(callback_id, &panel_id, ctx_val, None)
            .map(|(node, _)| node)
    }

    /// Build `ctx.input` (`{ text, cursor }`) once, so it can be shared by
    /// reference across the panels of a frame like `state`. The buffer can
    /// hold megabytes of pasted text; this is the one copy a frame makes of
    /// it on the way into Lua.
    pub fn input_value(
        &self,
        text: &str,
        cursor: usize,
        selection: Option<(usize, usize)>,
        images: impl Iterator<Item = u32>,
    ) -> Result<Value> {
        let table = self.lua.create_table().map_err(lua_err)?;
        let mut images = images.peekable();
        if images.peek().is_some() {
            let attached = self.lua.create_sequence_from(images).map_err(lua_err)?;
            table.set("images", attached).map_err(lua_err)?;
        }
        table.set("text", text).map_err(lua_err)?;
        table.set("cursor", cursor).map_err(lua_err)?;
        if let Some((start, stop)) = selection {
            let sel = self.lua.create_table().map_err(lua_err)?;
            sel.set("start", start).map_err(lua_err)?;
            sel.set("stop", stop).map_err(lua_err)?;
            table.set("selection", sel).map_err(lua_err)?;
        }
        Ok(Value::Table(table))
    }

    /// One of the question driver's entry points, compiled on first use.
    fn question_fn(
        &self,
        pick: impl Fn(&QuestionFns) -> &mlua::RegistryKey,
    ) -> Result<mlua::Function> {
        let mut cache = self
            .question_card
            .lock()
            .map_err(|e| anyhow!("question card cache poisoned: {e}"))?;
        if cache.fns.is_none() {
            let (render, key, hide, rev): (
                mlua::Function,
                mlua::Function,
                mlua::Function,
                mlua::Function,
            ) = self
                .lua
                .load(
                    "local card = require('rb.ui.cards.question') \
                     return function(vm, ctx) return card.render(vm, ctx) end, \
                            function(vm, key) return card.key(vm, key) end, \
                            function(id) return card.hide(id) end, \
                            function(id) return card.rev(id) end",
                )
                .eval()?;
            cache.fns = Some(QuestionFns {
                render: self.lua.create_registry_value(render)?,
                key: self.lua.create_registry_value(key)?,
                hide: self.lua.create_registry_value(hide)?,
                rev: self.lua.create_registry_value(rev)?,
            });
        }
        let fns = cache.fns.as_ref().expect("set above");
        Ok(self.lua.registry_value(pick(fns))?)
    }

    /// The card's own revision in Lua for question `id`: what moves when a
    /// key, a refusal or a replacement changes what the card shows.
    fn question_rev(&self, id: &str) -> u64 {
        let Ok(rev) = self.question_fn(|fns| &fns.rev) else {
            return 0;
        };
        rev.call::<Option<u64>>(id).ok().flatten().unwrap_or(0)
    }

    /// The question card a frame draws, from the shipped
    /// `rb.ui.cards.question` driver: the float node it paints at, nothing
    /// when the card drew nothing on purpose, or a failure when the card
    /// could not draw — Rust's minimal card takes over. A card drawn for
    /// the same question, screen, revision, highlights, options and hooks
    /// is the card of the frame before: Lua does not run for it.
    pub(crate) fn question_card_render(
        &self,
        vm: &serde_json::Value,
        ctx: &serde_json::Value,
    ) -> Result<crate::lua::QuestionCardDraw> {
        let id = vm
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let key_of = |rev: u64| -> Option<QuestionCardKey> {
            Some(QuestionCardKey {
                vm: json_hash(vm),
                ctx: json_hash(ctx),
                rev,
                highlights: self.registries.themes.lock().ok()?.generation(),
                options: self.options.patch_generation(),
                hooks: self.registries.surfaces.lock().ok()?.generation(),
            })
        };
        let before = key_of(self.question_rev(&id));
        if let Some(key) = before
            && let Ok(cache) = self.question_card.lock()
            && let Some((held, draw)) = &cache.drawn
            && *held == key
        {
            return Ok(draw.clone());
        }
        let drawn = self.question_card_draw(vm, ctx)?;
        if matches!(
            drawn,
            crate::lua::QuestionCardDraw::Node(_) | crate::lua::QuestionCardDraw::Nothing
        ) && let Some(key) = key_of(self.question_rev(&id))
            && let Ok(mut cache) = self.question_card.lock()
        {
            cache.renders += 1;
            cache.drawn = Some((key, drawn.clone()));
        }
        Ok(drawn)
    }

    /// How many times the question card was drawn by Lua since the host
    /// began: a frame the cache answers does not count.
    #[cfg(test)]
    pub(crate) fn question_card_renders(&self) -> u64 {
        self.question_card.lock().map_or(0, |cache| cache.renders)
    }

    fn question_card_draw(
        &self,
        vm: &serde_json::Value,
        ctx: &serde_json::Value,
    ) -> Result<crate::lua::QuestionCardDraw> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        let draw = self.question_fn(|fns| &fns.render)?;
        let vm = json_to_lua_value(&self.lua, vm)?;
        let ctx = json_to_lua_value(&self.lua, ctx)?;
        let raw = with_deadline(&self.lua, deadline, || draw.call::<mlua::Value>((vm, ctx)))
            .map_err(|e| anyhow!("question card: {e}"))?;
        match raw {
            mlua::Value::Nil => Ok(crate::lua::QuestionCardDraw::Failed),
            mlua::Value::Boolean(false) => Ok(crate::lua::QuestionCardDraw::Nothing),
            other => {
                let node = render_node_from_lua_value(other)
                    .map_err(|e| anyhow!("question card output: {e}"))?;
                let budget = RenderBudget {
                    max_text_bytes: self.budget.max_render_bytes,
                    ..Default::default()
                };
                validate_render_tree(&node, &budget)
                    .map_err(|e| anyhow!("question card output: {e}"))?;
                Ok(crate::lua::QuestionCardDraw::Node(Box::new(node)))
            }
        }
    }

    /// One key for the question card, from the same driver. `Ok(true)` when
    /// the answer went out (the card waits for the close), `Ok(false)` when
    /// the key changed the card or was nothing it takes; an error is a
    /// driver that broke, and the minimal Rust card takes the keys.
    pub(crate) fn question_card_key(
        &self,
        vm: &serde_json::Value,
        key: &serde_json::Value,
    ) -> Result<bool> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        let take = self.question_fn(|fns| &fns.key)?;
        let vm = json_to_lua_value(&self.lua, vm)?;
        let key = json_to_lua_value(&self.lua, key)?;
        let answered = with_deadline(&self.lua, deadline, || take.call::<mlua::Value>((vm, key)))
            .map_err(|e| anyhow!("question card keys: {e}"))?;
        Ok(matches!(
            &answered,
            mlua::Value::String(s) if s.as_bytes() == b"answered"
        ))
    }

    /// Tell the driver the question `id` closed, so its card state goes and
    /// a replacement that asked to know is told.
    pub(crate) fn question_card_hide(&self, id: &str) -> Result<()> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        let hide = self.question_fn(|fns| &fns.hide)?;
        let id = json_to_lua_value(&self.lua, &serde_json::Value::String(id.to_string()))?;
        with_deadline(&self.lua, deadline, || hide.call::<mlua::Value>((id,)))
            .map_err(|e| anyhow!("question card hide: {e}"))?;
        Ok(())
    }

    /// Carry the panel ctx's frame fields (mode, nav, search, diagnostics)
    /// into the shared state table, moving its `_rev` on when any of them
    /// changed, so the state a hook hashes never changes behind the caches'
    /// backs. See [`patch_panel_state_fields`].
    fn patch_state_ctx(lua: &Lua, state: &Value, ctx: &Table) -> Result<()> {
        if patch_panel_state_fields(lua, state, ctx).map_err(lua_err)? {
            bump_state_rev(state).map_err(lua_err)?;
        }
        Ok(())
    }

    /// Call a panel render callback, injecting pre-converted, per-frame-shared
    /// `state`, `diagnostics` and `input` Lua tables.
    ///
    /// `ctx` carries only the small per-panel fields (panel id, area, mode,
    /// ...). The large, panel-invariant `state`, `diagnostics` and `input`
    /// tables are converted to Lua once per frame in `draw()` and shared (by
    /// reference) across every panel here, instead of being deep-cloned and
    /// rebuilt per panel.
    /// Preparation runs once, before geometry is published. Its closure owns
    /// width-laid-out content; only that closure runs after height allocation.
    pub(crate) fn prepare_panel(
        &self,
        callback_id: &str,
        ctx: serde_json::Value,
        shared: (&Value, &Value, &Value),
    ) -> Result<(u16, mlua::Function)> {
        let ctx = json_to_lua_value(&self.lua, &ctx)?;
        if let Value::Table(table) = &ctx {
            table.set("state", shared.0.clone())?;
            table.set("diagnostics", shared.1.clone())?;
            table.set("input", shared.2.clone())?;
            Self::patch_state_ctx(&self.lua, shared.0, table)?;
        }
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        let (rows, render): (f64, mlua::Function) =
            with_deadline(&self.lua, deadline, || func.call(ctx))?;
        if !rows.is_finite() || rows < 0.0 || rows.fract() != 0.0 {
            return Err(anyhow!(
                "panel preparation must return nonnegative integer rows"
            ));
        }
        Ok((rows.min(u16::MAX as f64) as u16, render))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn call_panel_render_shared(
        &self,
        callback_id: &str,
        panel_id: &str,
        ctx: serde_json::Value,
        state: &Value,
        diagnostics: &Value,
        input: &Value,
        prepared: Option<&mlua::Function>,
    ) -> Result<(RenderNode, PanelRenderSplits)> {
        let ctx_start = Instant::now();
        let ctx_val = json_to_lua_value(&self.lua, &ctx)?;
        if let Value::Table(table) = &ctx_val {
            table.set("state", state.clone())?;
            table.set("diagnostics", diagnostics.clone())?;
            table.set("input", input.clone())?;
            Self::patch_state_ctx(&self.lua, state, table)?;
        }
        let ctx_us = ctx_start.elapsed().as_micros() as u64;
        let (node, mut splits) =
            self.run_panel_callback(callback_id, panel_id, ctx_val, prepared)?;
        splits.ctx_us = ctx_us;
        Ok((node, splits))
    }

    /// Shared tail for the panel-render entry points: clears stale panel state,
    /// invokes the callback under the render deadline, and validates the tree.
    fn run_panel_callback(
        &self,
        callback_id: &str,
        panel_id: &str,
        ctx_val: Value,
        prepared: Option<&mlua::Function>,
    ) -> Result<(RenderNode, PanelRenderSplits)> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.panel_render_ms);
        if !panel_id.is_empty() {
            self.registries
                .panel_state
                .lock()
                .map_err(|e| anyhow!("panel state mutex poisoned: {e}"))?
                .remove(panel_id);
        }
        let func = if let Some(prepared) = prepared {
            prepared.clone()
        } else {
            let key = self.get_callback_key(callback_id)?;
            self.lua.registry_value::<mlua::Function>(&key)?
        };
        let lua_start = Instant::now();
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>(ctx_val))
            .map_err(|e| anyhow!("panel render '{}': {e}", callback_id))?;
        let lua_us = lua_start.elapsed().as_micros() as u64;
        let node_start = Instant::now();
        let node = render_node_from_lua_value(raw)?;
        let budget = RenderBudget {
            max_text_bytes: self.budget.max_render_bytes,
            ..Default::default()
        };
        validate_render_tree(&node, &budget)
            .map_err(|e| anyhow!("panel render '{}' output: {e}", callback_id))?;
        let node_us = node_start.elapsed().as_micros() as u64;
        let splits = PanelRenderSplits {
            ctx_us: 0,
            lua_us,
            node_us,
        };
        Ok((node, splits))
    }

    pub fn panel_state(&self, panel_id: &str) -> Option<serde_json::Value> {
        let states = self.registries.panel_state.lock().ok()?;
        let slots = self.registries.item_maps.lock().ok()?;
        super::item_map::merged_panel(&states, &slots, panel_id)
    }

    /// The panel value without its `item_map`, for the draw loop, which keeps
    /// the list itself and asks `take_item_map_update` for changes.
    pub fn panel_state_bare(&self, panel_id: &str) -> Option<serde_json::Value> {
        self.registries
            .panel_state
            .lock()
            .ok()
            .and_then(|state| state.get(panel_id).cloned())
    }

    /// What changed in a panel's `item_map` since the last call.
    pub fn take_item_map_update(&self, panel_id: &str) -> Option<ItemMapUpdate> {
        let mut slots = self.registries.item_maps.lock().ok()?;
        Some(slots.get_mut(panel_id)?.take_update())
    }

    /// A copy of a panel's whole `item_map` (`Null` when it has none).
    pub fn item_map_full(&self, panel_id: &str) -> serde_json::Value {
        self.registries
            .item_maps
            .lock()
            .ok()
            .and_then(|slots| slots.get(panel_id).map(|slot| slot.full()))
            .unwrap_or(serde_json::Value::Null)
    }

    /// Call a statusline segment render callback.
    pub fn call_statusline_segment(
        &self,
        callback_id: &str,
        state: serde_json::Value,
    ) -> Result<SegmentRender> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.status_segment_ms);
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        let state_val = json_to_lua_value(&self.lua, &state)?;
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>(state_val))
            .map_err(|e| anyhow!("statusline segment '{}': {e}", callback_id))?;
        segment_render_from_lua_value(raw)
            .map_err(|e| anyhow!("statusline segment '{}' output: {e}", callback_id))
    }

    /// Call a command run callback.
    pub fn call_command(&self, callback_id: &str, ctx: serde_json::Value) -> Result<CommandResult> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        let ctx_val = build_command_ctx(&self.lua, ctx)?;
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>(ctx_val))
            .map_err(|e| anyhow!("command '{}': {e}", callback_id))?;
        command_result_from_lua_value(raw)
            .map_err(|e| anyhow!("command '{}' output: {e}", callback_id))
    }

    /// Call `function` of the module `module` with a `ctx` table, as a
    /// command: what it returns is a command result. The runtime asks the
    /// UI's Lua this way where a module of the runtime does the asking (a
    /// file of the same module path in the config dir replaces it).
    pub fn call_module(
        &self,
        module: &str,
        function: &str,
        ctx: serde_json::Value,
    ) -> Result<CommandResult> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let require: mlua::Function = self.lua.globals().get("require")?;
        let ctx_val = build_command_ctx(&self.lua, ctx)?;
        let raw: Value = with_deadline(&self.lua, deadline, || {
            let table: mlua::Table = require.call(module)?;
            let func: mlua::Function = table.get(function)?;
            func.call::<Value>(ctx_val)
        })
        .map_err(|e| anyhow!("{module}.{function}: {e}"))?;
        command_result_from_lua_value(raw).map_err(|e| anyhow!("{module}.{function} output: {e}"))
    }

    /// Call a Lua callback that takes a `ctx` table and returns a string. Used
    /// to resolve function-shaped dictation prompts `(ctx) -> string` at
    /// recording time, on the runtime thread, before the pipeline is spawned
    /// (so no Lua ever touches the background task).
    pub fn call_string_callback(
        &self,
        callback_id: &str,
        ctx: serde_json::Value,
    ) -> Result<String> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let key = self.get_callback_key(callback_id)?;
        let func: mlua::Function = self.lua.registry_value(&key)?;
        let ctx_val = json_to_lua_value(&self.lua, &ctx)?;
        let raw: Value = with_deadline(&self.lua, deadline, || func.call::<Value>(ctx_val))
            .map_err(|e| anyhow!("callback '{}': {e}", callback_id))?;
        match raw {
            Value::String(s) => Ok(s.to_str().map_err(map_lua)?.to_string()),
            other => Err(anyhow!(
                "callback '{}' must return a string, got {:?}",
                callback_id,
                other.type_name()
            )),
        }
    }

    /// Call the `claim_error` function of a `rb.ui.ipc.send` call with the
    /// failure's text, and drop it: a claim is answered once.
    pub fn call_error_claim(&self, callback_id: &str, message: &str) -> Result<()> {
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let func = {
            let key = self.get_callback_key(callback_id)?;
            self.lua.registry_value::<mlua::Function>(&key)?
        };
        self.drop_callback(callback_id);
        with_deadline(&self.lua, deadline, || func.call::<()>(message.to_string()))
            .map_err(|e| anyhow!("callback '{}': {e}", callback_id))
    }

    /// Forget a callback function.
    pub fn drop_callback(&self, callback_id: &str) {
        self.registries
            .callbacks
            .lock()
            .unwrap()
            .remove(callback_id);
    }

    // -----------------------------------------------------------------------
    // Private helpers
    // -----------------------------------------------------------------------

    pub(super) fn get_callback_key(&self, callback_id: &str) -> Result<mlua::RegistryKey> {
        let callbacks = self.registries.callbacks.lock().unwrap();
        // mlua::RegistryKey does not impl Clone; we work around by keeping a
        // reference inside the lock. Instead, we store RegistryKeys in a
        // way that allows us to retrieve them by using lua.registry_value.
        // The actual key needs to be accessed inside the lock. We have to
        // return an owned key, but RegistryKey is not Clone.
        // Workaround: look up the callback then get the function directly.
        drop(callbacks);
        // Re-lock and get the function value from the registry.
        let cbs = self.registries.callbacks.lock().unwrap();
        let key = cbs
            .get(callback_id)
            .ok_or_else(|| anyhow!("callback '{}' not found", callback_id))?;
        // We need to return the RegistryKey but it's not Clone.
        // We'll look up the function directly.
        let func: mlua::Function = self.lua.registry_value(key)?;
        // Store it temporarily and return as a new registry key.
        drop(cbs);
        let new_key = self.lua.create_registry_value(func)?;
        Ok(new_key)
    }
}

#[cfg(test)]
mod measure_tests {
    use super::*;

    #[test]
    fn responsive_layout_containers_are_bounded_and_branch_local() {
        let host = UiLuaHost::new().unwrap();
        host.lua.load(r#"
            rb.ui.layout.register('responsive', {root={direction='vertical', children={
                {container={direction='vertical', children={
                    {panel='input', height=3, measure='function(s,w) assert(w == math.min(75,s.viewport.width)); return s.input.visual_rows+s.input.frame_rows end'},
                }}, max_width=75,max_height=9,align_x='center',align_y='center',
                    when=function(s) assert(s.transcript == nil); return s.conversation_empty end},
                {container={direction='horizontal',children={
                    {panel='input',grow=1},
                    {container={panel='sidebar'},width=42,when=function(s) return s.viewport.width>=120 end},
                }},when=function(s) return not s.conversation_empty end},
            }}})
        "#).exec().unwrap();
        let registry = host.registries.layouts.lock().unwrap().clone();
        let mut snapshot = TuiSnapshot::default();
        for empty in [true, false] {
            snapshot.transcript.streaming.waiting = !empty;
            for width in [1, 74, 75, 100, 119, 120, 160] {
                host.set_layout_viewport(width, 30);
                let hidden = registry
                    .when_callbacks("responsive")
                    .into_iter()
                    .filter_map(|(key, cb)| {
                        (!host
                            .call_layout_container_predicate(&cb, &snapshot)
                            .unwrap())
                        .then_some(key)
                    })
                    .collect();
                let rects = registry
                    .solve_measured_checked(
                        "responsive",
                        ratatui::layout::Rect::new(0, 0, width, 30),
                        &hidden,
                        &mut |panel, width| {
                            panel.measure.as_ref().map(|source| {
                                host.call_layout_measure(
                                    source,
                                    &snapshot,
                                    width,
                                    1,
                                    2,
                                    Instant::now() + std::time::Duration::from_secs(1),
                                )
                                .unwrap()
                            })
                        },
                    )
                    .unwrap()
                    .unwrap();
                if empty {
                    assert_eq!(rects["input"].width, width.min(75));
                    assert_eq!(rects["input"].x, width.saturating_sub(75) / 2);
                    assert_eq!(rects["input"].y, 10);
                    assert_eq!(rects["input"].height, 3);
                    assert!(!rects.contains_key("sidebar"));
                } else {
                    assert_eq!(rects.contains_key("sidebar"), width >= 120);
                    assert_eq!(
                        rects["input"].width,
                        if width >= 120 { width - 42 } else { width }
                    );
                }
            }
        }
    }

    #[test]
    fn layout_container_rejects_bad_bounds_and_alignment() {
        let host = UiLuaHost::new().unwrap();
        for property in [
            "max_width=-1",
            "max_height=65536",
            "padding=-1",
            "align_x='middle'",
            "when=true",
        ] {
            assert!(host.lua.load(format!("rb.ui.layout.register('bad', {{root={{container={{panel='input'}},{property}}}}})")).exec().is_err(), "{property}");
        }
    }

    #[test]
    fn observation_visibility_uses_bounded_facts_not_child_history() {
        let host = UiLuaHost::new().unwrap();
        host.lua
            .load(
                r#"
                rb.ui.layout.register('observation-chrome', {
                    root = { container = { panel = 'sidebar' }, when = function(s)
                        assert(type(s.observation) == 'boolean')
                        assert(s.transcript == nil)
                        return not s.observation
                    end }
                })
            "#,
            )
            .exec()
            .unwrap();
        let callbacks = host
            .registries
            .layouts
            .lock()
            .unwrap()
            .when_callbacks("observation-chrome");
        let callback = &callbacks[0].1;
        let mut snapshot = TuiSnapshot::default();
        assert!(
            host.call_layout_container_predicate(callback, &snapshot)
                .unwrap()
        );
        snapshot.session_id = Some("parent".into());
        snapshot.begin_observation("observer".into(), "child".into());
        let mut expected = layout_measure_state(&snapshot, 80, 1);
        assert_eq!(expected["observation"], true);
        snapshot
            .observation
            .as_mut()
            .unwrap()
            .view
            .transcript
            .streaming
            .text = "x".repeat(8 * 1024 * 1024);
        assert_eq!(layout_measure_state(&snapshot, 80, 1), expected);
        assert!(
            !host
                .call_layout_container_predicate(callback, &snapshot)
                .unwrap()
        );
        assert_eq!(
            host.call_layout_measure(
                "function(s) assert(s.transcript == nil); return s.observation and 0 or 1 end",
                &snapshot,
                80,
                1,
                2,
                Instant::now() + std::time::Duration::from_secs(1),
            )
            .unwrap(),
            0
        );
        snapshot.observation = None;
        expected["observation"] = serde_json::json!(false);
        expected["conversation_empty"] = serde_json::json!(true);
        assert_eq!(layout_measure_state(&snapshot, 80, 1), expected);
        assert!(
            host.call_layout_container_predicate(callback, &snapshot)
                .unwrap()
        );
    }

    #[test]
    fn sizing_projection_is_bounded_independent_of_session_payloads() {
        let mut snapshot = TuiSnapshot::default();
        let small = layout_measure_state(&snapshot, 80, 1);
        // These unbounded values must not even enter the measurement JSON.
        snapshot.runs.by_id.insert(
            "large".into(),
            serde_json::json!("x".repeat(8 * 1024 * 1024)),
        );
        snapshot.transcript.streaming.text = "x".repeat(8 * 1024 * 1024);
        let mut expected = small;
        expected["conversation_empty"] = serde_json::json!(false);
        assert_eq!(layout_measure_state(&snapshot, 80, 1), expected);
        snapshot.status.model = "界".repeat(1024 * 1024);
        let projected = layout_measure_state(&snapshot, 80, 1);
        assert_eq!(
            projected["status"]["model"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            256
        );
        assert!(serde_json::to_vec(&projected).unwrap().len() < 2048);
        let host = UiLuaHost::new().unwrap();
        assert_eq!(
            host.call_layout_measure(
                "function(s, w) assert(s.transcript == nil and s.runs.by_id == nil); return w end",
                &snapshot,
                80,
                1,
                2,
                Instant::now() + std::time::Duration::from_secs(1)
            )
            .unwrap(),
            80
        );
        assert!(
            host.call_layout_measure(
                "function() return 1 end",
                &snapshot,
                80,
                1,
                2,
                Instant::now()
            )
            .is_err()
        );
    }
}
