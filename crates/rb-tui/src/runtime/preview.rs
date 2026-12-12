//! Daemon-free preview. Rendering and scroll actions belong to the runtime;
//! effects, commands, clipboard access and plugin requests are never pumped.
use super::*;
use rb_schema::transcript::TranscriptMessage;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};

const DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_ENTRIES: usize = 8192;
const MAX_DEPTH: usize = 16;

type Signatures = BTreeMap<PathBuf, u64>;

/// Follow the same links as the loader, but visit each canonical directory
/// only once. Entry, depth and byte limits also bound external linked trees.
fn signatures(config_dir: &Path) -> Result<Signatures> {
    fn visit(
        path: &Path,
        depth: usize,
        left: &mut usize,
        bytes_left: &mut u64,
        out: &mut Signatures,
        visited: &mut std::collections::BTreeSet<PathBuf>,
    ) -> Result<()> {
        anyhow::ensure!(*left > 0, "preview watch exceeds {MAX_ENTRIES} entries");
        *left -= 1;
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if meta.is_dir() {
            if !visited.insert(std::fs::canonicalize(path)?) {
                return Ok(());
            }
            anyhow::ensure!(
                depth < MAX_DEPTH,
                "preview watch exceeds {MAX_DEPTH} directory levels"
            );
            let mut entries = std::fs::read_dir(path)?
                .filter(|entry| match entry {
                    Ok(entry) => !matches!(
                        entry.file_name().to_str(),
                        Some(
                            ".git"
                                | ".hg"
                                | ".svn"
                                | "target"
                                | "node_modules"
                                | ".venv"
                                | "__pycache__"
                        )
                    ),
                    Err(_) => true,
                })
                .take(*left + 1)
                .collect::<std::io::Result<Vec<_>>>()?;
            anyhow::ensure!(
                entries.len() <= *left,
                "preview watch exceeds {MAX_ENTRIES} entries"
            );
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                visit(&entry.path(), depth + 1, left, bytes_left, out, visited)?;
            }
        } else if meta.is_file()
            && (path.extension().is_some_and(|e| e == "lua")
                || path.file_name().is_some_and(|n| n == "plugin.json"))
        {
            let read_len = meta.len().min(1024 * 1024);
            anyhow::ensure!(
                *bytes_left >= read_len,
                "preview watch exceeds 16 MiB of source"
            );
            *bytes_left -= read_len;
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            meta.len().hash(&mut hash);
            meta.modified().ok().hash(&mut hash);
            // Content catches same-size writes even on coarse timestamp filesystems.
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(1024 * 1024)
                .read_to_end(&mut bytes)?;
            bytes.hash(&mut hash);
            out.insert(path.to_owned(), hash.finish());
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    let mut left = MAX_ENTRIES;
    let mut bytes_left = 16 * 1024 * 1024;
    let mut visited = std::collections::BTreeSet::new();
    visit(
        config_dir,
        0,
        &mut left,
        &mut bytes_left,
        &mut out,
        &mut visited,
    )?;
    Ok(out)
}

struct Watch {
    config_dir: PathBuf,
    seen: Signatures,
    changed: Option<Instant>,
}

impl Watch {
    fn new(config_dir: &Path) -> Result<Self> {
        let config_dir = std::path::absolute(config_dir)?;
        let seen = signatures(&config_dir)?;
        Ok(Self {
            config_dir,
            seen,
            changed: None,
        })
    }

    fn poll(&mut self, now: Instant) -> Result<bool> {
        let next = signatures(&self.config_dir)?;
        if next != self.seen {
            self.seen = next;
            self.changed = Some(now);
        }
        if self
            .changed
            .is_some_and(|at| now.duration_since(at) >= DEBOUNCE)
        {
            self.changed = None;
            return Ok(true);
        }
        Ok(false)
    }
}

/// Resolve local UI plugins without running the daemon's config or plugin halves.
fn plugins(sources: &UiPluginSources) -> Result<Vec<UiPlugin>> {
    // The bundled plugins come in load order, optional dependencies
    // included, which the infos do not carry: keep it.
    let mut by_name: Vec<UiPlugin> = sources.bundled();
    let dir = sources.config_dir.join("plugins");
    if dir.is_dir() {
        let mut entries = std::fs::read_dir(dir)?
            .take(MAX_ENTRIES + 1)
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        anyhow::ensure!(entries.len() <= MAX_ENTRIES, "too many preview plugins");
        for entry in entries {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let root = entry.path();
            let manifest_path = root.join("plugin.json");
            if !manifest_path.is_file() {
                continue;
            }
            let manifest: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&manifest_path)?)?;
            let name = manifest
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("{}: missing plugin name", manifest_path.display()))?;
            let plugin_root = rb_lua::PluginRoot::Dir(root.clone());
            if plugin_root.list("ui").is_empty() && plugin_root.list("after/ui").is_empty() {
                by_name.retain(|p| p.name() != name);
                continue;
            }
            let opts: serde_json::Map<String, serde_json::Value> = manifest
                .get("config")
                .and_then(|v| v.as_object())
                .into_iter()
                .flatten()
                .filter_map(|(key, spec)| {
                    spec.get("default")
                        .filter(|v| !v.is_null())
                        .map(|v| (key.clone(), v.clone()))
                })
                .collect();
            let info = serde_json::from_value(serde_json::json!({
                "name": name,
                "version": manifest.get("version").and_then(|v| v.as_str()).unwrap_or("0.0.0"),
                "origin": { "kind": "user" }, "root": root, "enabled": true,
                "halves": { "ui": true },
                "depends": manifest.get("depends").cloned().unwrap_or_else(|| serde_json::json!({})),
                "opts": opts,
            }))?;
            let plugin = UiPlugin {
                info,
                root: plugin_root,
            };
            match by_name.iter().position(|p| p.name() == name) {
                Some(at) => by_name[at] = plugin,
                None => by_name.push(plugin),
            }
        }
    }
    let mut ordered = Vec::new();
    while !by_name.is_empty() {
        let at = by_name
            .iter()
            .position(|p| {
                p.info
                    .depends
                    .keys()
                    .all(|d| !by_name.iter().any(|q| q.name() == d))
            })
            .ok_or_else(|| anyhow!("preview UI plugin dependency cycle"))?;
        ordered.push(by_name.remove(at));
    }
    Ok(ordered)
}

pub(super) fn build_host(config_dir: &Path, plugins: &[UiPlugin]) -> Result<crate::lua::UiLoaded> {
    let loaded = crate::lua::load_read_only(&crate::lua::UiLoadPlan {
        plugins,
        config_dir,
        build: &crate::lua::UiBuild::default(),
    })?;
    if let Some(problem) = loaded.problems.iter().find(|p| p.error) {
        return Err(anyhow!("{}", problem.message));
    }
    loaded.host.validate_registries()?;
    Ok(loaded)
}

struct Preview {
    ui: headless::HeadlessUi,
    error: Option<String>,
}

impl Preview {
    fn new(
        config_dir: PathBuf,
        bundle: crate::lua::Bundle,
        transcript: Option<Vec<TranscriptMessage>>,
    ) -> Result<Self> {
        let sources = UiPluginSources {
            bundle,
            config_dir: config_dir.clone(),
        };
        let wanted = plugins(&sources)?;
        let mut ui =
            headless::HeadlessUi::configured(wanted, bundle, config_dir, (80, 24), true, None)?;
        ui.rt.snapshot.transcript.messages = transcript.unwrap_or_else(demo);
        ui.rt.begin_lua_ui();
        ui.rt.lua.registries.effects.drain();
        ui.rt.lua.take_plugin_requests();
        Ok(Self { ui, error: None })
    }

    fn reload(&mut self) {
        let rt = &mut self.ui.rt;
        let result =
            plugins(&rt.plugin_sources).and_then(|wanted| build_host(&rt.config_dir, &wanted));
        match result {
            Ok(loaded) => {
                rt.diagnostics
                    .clear_kind(crate::diagnostics::UiDiagnosticKind::ConfigLoad);
                lifecycle::report_load_problems(&mut rt.diagnostics, &loaded.problems);
                rt.ui_plugins = loaded.plugins;
                rt.replace_lua_host(loaded.host);
                rt.render_cache = PanelRenderCache::new();
                for problem in &loaded.problems {
                    rt.host_notice(super::lua_ui::HostNotice::load_problem(problem));
                }
                self.error = None;
            }
            Err(e) => self.fail(format!("UI reload failed: {e}")),
        }
    }

    fn fail(&mut self, message: String) {
        if self.error.as_ref() != Some(&message) {
            self.ui.rt.diagnostics.push(UiDiagnostic {
                kind: UiDiagnosticKind::ConfigLoad,
                severity: UiDiagnosticSeverity::Error,
                message: message.clone(),
                source: None,
                registry_id: None,
            });
            self.ui
                .rt
                .host_notice(super::lua_ui::HostNotice::load_problem(
                    &crate::lua::UiLoadProblem {
                        plugin: None,
                        file: None,
                        message: message.clone(),
                        error: true,
                    },
                ));
        }
        self.error = Some(message);
    }

    async fn event(&mut self, event: Event) -> Result<bool> {
        let rows = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL))
                {
                    return Ok(true);
                }
                match key.code {
                    KeyCode::Up => Some(1),
                    KeyCode::Down => Some(-1),
                    KeyCode::PageUp => Some(10),
                    KeyCode::PageDown => Some(-10),
                    KeyCode::Home => Some(i16::MAX),
                    KeyCode::End => Some(i16::MIN),
                    _ => None,
                }
            }
            Event::Mouse(mouse) => {
                self.ui.rt.handle_mouse(mouse).await?;
                None
            }
            Event::Resize(w, h) => {
                self.ui.rt.terminal_resized(w, h);
                None
            }
            _ => None,
        };
        if let Some(rows) = rows {
            self.ui
                .rt
                .dispatch_action(UiAction::Scroll {
                    panel: "transcript".into(),
                    rows,
                })
                .await?;
        }
        Ok(false)
    }

    fn draw(&mut self, frame: &mut ratatui::Frame) -> Result<()> {
        let area = frame.area();
        self.ui.rt.draw_in_area(
            frame,
            Rect {
                height: area.height.saturating_sub(1),
                ..area
            },
        )?;
        // A renderer can queue effects every frame; discard, never execute.
        self.ui.rt.lua.registries.effects.drain();
        self.ui.rt.lua.take_plugin_requests();
        let area = frame.area();
        if area.height > 0 {
            let text = self
                .error
                .as_deref()
                .unwrap_or("UI preview (read-only) · arrows/PgUp/PgDn scroll · q/Ctrl-C exit");
            frame.render_widget(
                ratatui::widgets::Paragraph::new(text).style(
                    ratatui::style::Style::default()
                        .fg(if self.error.is_some() {
                            ratatui::style::Color::Red
                        } else {
                            ratatui::style::Color::Cyan
                        })
                        .bg(ratatui::style::Color::Black),
                ),
                Rect::new(area.x, area.bottom() - 1, area.width, 1),
            );
        }
        Ok(())
    }
}

fn demo() -> Vec<TranscriptMessage> {
    use rb_schema::transcript::{ContentBlock, Role};
    let input =
        serde_json::json!({"path":"example.lua", "old_string":"dark", "new_string":"light"});
    vec![
        TranscriptMessage::user_text("Show me the UI preview."),
        TranscriptMessage::assistant_text(
            "# Live UI preview\n\nEdit **init.lua**, Lua helpers or UI plugins to reload automatically.\n\n- This transcript stays in memory\n- No daemon, provider or tools run\n- Scroll with arrows and Page Up/Down\n\n```rust\nprintln!(\"Hello, preview!\");\n```\n\n| Feature | Status |\n| --- | --- |\n| Markdown | Ready |\n| Hot reload | Watching |\n\n> Invalid edits keep the last working layout.",
        ),
        TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "preview-edit".into(),
                name: "edit_file".into(),
                input: input.clone(),
                preview: None,
            }],
        ),
        TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "preview-edit".into(),
                output: "Updated example.lua (demo only; no file was changed).".into(),
                is_error: false,
                tool_name: Some("edit_file".into()),
                input: Some(input),
                display: Some(serde_json::json!({"diff":[{"path":"example.lua","hunks":[{
                    "old_start":1,"new_start":1,"lines":[
                        {"kind":"remove","text":"local theme = 'dark'"},
                        {"kind":"add","text":"local theme = 'light'"}
                    ]
                }]}]})),
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        ),
        TranscriptMessage::assistant_text(
            "The sample edit above demonstrates a tool card and a diff. Nothing was executed.",
        ),
    ]
}

pub(crate) async fn run(
    config_dir: PathBuf,
    bundle: crate::lua::Bundle,
    transcript: Option<Vec<TranscriptMessage>>,
) -> Result<()> {
    let config_dir = std::path::absolute(config_dir)?;
    let mut watch = Watch::new(&config_dir)?;
    let mut preview = Preview::new(config_dir, bundle, transcript)?;
    let mut terminal = terminal::enter(true);
    // Terminal teardown also runs on errors from draw or the event stream.
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            terminal::restore();
        }
    }
    let _restore = Restore;
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut watch_failed = false;
    loop {
        let mut result = Ok(());
        terminal.draw(|frame| result = preview.draw(frame))?;
        result?;
        tokio::select! {
            _ = tick.tick() => match watch.poll(Instant::now()) {
                Ok(changed) => {
                    if changed || watch_failed { preview.reload(); }
                    watch_failed = false;
                }
                Err(e) => {
                    watch_failed = true;
                    preview.fail(format!("UI watch failed: {e}"));
                }
            },
            event = events.next() => match event {
                Some(Ok(event)) => if preview.event(event).await? { break; },
                Some(Err(e)) => return Err(e.into()), None => break,
            },
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn write_config(path: &Path, source: &str) {
        std::fs::write(path, format!("{source}\n")).unwrap();
    }

    fn preview(dir: &Path) -> Preview {
        Preview::new(dir.to_owned(), crate::lua::test_support::bundle(), None).unwrap()
    }

    fn screen(preview: &mut Preview) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut result = Ok(());
        terminal.draw(|frame| result = preview.draw(frame)).unwrap();
        result.unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn watcher_debounces_helpers_creation_deletion_and_atomic_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = Watch::new(dir.path()).unwrap();
        let start = Instant::now();
        let lua = dir.path().join("helper.lua");
        std::fs::write(&lua, "return 'a'").unwrap();
        assert!(!watch.poll(start).unwrap());
        std::fs::write(&lua, "return 'b'").unwrap();
        assert!(!watch.poll(start + DEBOUNCE).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 2).unwrap());
        assert!(!watch.poll(start + DEBOUNCE * 3).unwrap());
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "return 'c'").unwrap();
        std::fs::rename(&replacement, &lua).unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 4).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 5).unwrap());
        std::fs::remove_file(&lua).unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 6).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 7).unwrap());
        std::fs::write(dir.path().join("ignored.json"), "{}").unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 8).unwrap());
    }

    #[test]
    fn watcher_follows_linked_helpers_and_skips_symlink_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join("helpers")).unwrap();
        let mut watch = Watch::new(dir.path()).unwrap();
        let start = Instant::now();
        std::fs::write(external.path().join("helper.lua"), "return true").unwrap();
        assert!(!watch.poll(start).unwrap());
        assert!(watch.poll(start + DEBOUNCE).unwrap());
        let plugins = dir.path().join("plugins/test");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("plugin.json"), "{}").unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 2).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 3).unwrap());
    }

    #[test]
    fn watcher_follows_symlinked_roots_files_and_helper_directories() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = dir.path().join("config");
        symlink(config.path(), &root).unwrap();
        let target = external.path().join("source");
        std::fs::write(&target, "return 'a'").unwrap();
        symlink(&target, config.path().join("init.lua")).unwrap();
        let helpers = external.path().join("helpers");
        std::fs::create_dir(&helpers).unwrap();
        symlink(&helpers, config.path().join("helpers")).unwrap();
        symlink(config.path(), helpers.join("loop")).unwrap();
        let helper = helpers.join("label.lua");
        std::fs::write(&helper, "return 'a'").unwrap();
        let mut watch = Watch::new(&root).unwrap();
        let start = Instant::now();
        std::fs::write(&target, "return 'b'").unwrap();
        assert!(!watch.poll(start).unwrap());
        assert!(watch.poll(start + DEBOUNCE).unwrap());
        std::fs::write(&helper, "return 'b'").unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 2).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 3).unwrap());
        std::fs::write(config.path().join("new.lua"), "return true").unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 4).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 5).unwrap());
    }

    #[test]
    fn watcher_bounds_directory_depth() {
        let dir = tempfile::tempdir().unwrap();
        let mut path = dir.path().to_owned();
        for _ in 0..=MAX_DEPTH {
            path.push("nested");
        }
        std::fs::create_dir_all(path).unwrap();
        assert!(
            Watch::new(dir.path())
                .err()
                .unwrap()
                .to_string()
                .contains("directory levels")
        );
    }

    #[tokio::test]
    async fn saving_twice_leaves_one_copy_of_the_load_warnings() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            &dir.path().join("init.lua"),
            "rb.ui.keymap.unset('normal', '<C-c>')",
        );
        let mut preview = preview(dir.path());
        preview.reload();
        preview.reload();
        let copies = preview
            .ui
            .rt
            .diagnostics
            .all()
            .iter()
            .filter(|d| d.message.contains("no key quits or cancels in normal mode"))
            .count();
        assert_eq!(copies, 1);
    }

    #[tokio::test]
    async fn watcher_reload_preserves_transcript_scroll_and_recovers_after_failure() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("init.lua");
        let helper = dir.path().join("label.lua");
        std::fs::write(&helper, "return 'first-layout'").unwrap();
        write_config(
            &config,
            r#"
            local label = require('label')
            rb.ui.panel.replace('statusline', { render = function() return { kind = 'text', text = label } end })
        "#,
        );
        let mut preview = preview(dir.path());
        // Scroll only after the production renderer has measured the cold history.
        for _ in 0..10 {
            screen(&mut preview);
            if preview.ui.rt.surface.panel_state["transcript"]["loading"] != true {
                break;
            }
        }
        assert_ne!(
            preview.ui.rt.surface.panel_state["transcript"]["loading"],
            true
        );
        let transcript = preview.ui.rt.snapshot.transcript.messages.clone();
        preview
            .ui
            .rt
            .surface
            .scroll_offsets
            .insert("transcript".into(), 7);
        assert!(screen(&mut preview).contains("first-layout"));
        let scroll = preview.ui.rt.surface.scroll_offsets["transcript"];
        let mut watch = Watch::new(dir.path()).unwrap();
        let start = Instant::now();
        std::fs::write(&helper, "this is invalid lua").unwrap();
        assert!(!watch.poll(start).unwrap());
        assert!(watch.poll(start + DEBOUNCE).unwrap());
        preview.reload();
        assert!(preview.error.as_deref().unwrap().contains("reload failed"));
        assert!(screen(&mut preview).contains("first-layout"));
        assert_eq!(preview.ui.rt.snapshot.transcript.messages, transcript);
        assert_eq!(preview.ui.rt.surface.scroll_offsets["transcript"], scroll);
        assert!(
            preview
                .ui
                .diagnostics()
                .to_string()
                .contains("reload failed")
        );
        std::fs::write(&helper, "return 'fixed-layout'").unwrap();
        assert!(!watch.poll(start + DEBOUNCE * 2).unwrap());
        assert!(watch.poll(start + DEBOUNCE * 3).unwrap());
        preview.reload();
        assert!(preview.error.is_none());
        assert!(screen(&mut preview).contains("fixed-layout"));
        assert_eq!(preview.ui.rt.snapshot.transcript.messages, transcript);
        assert_eq!(preview.ui.rt.surface.scroll_offsets["transcript"], scroll);
        assert!(preview.ui.sent().is_empty());
    }

    #[tokio::test]
    async fn plugin_reload_is_transactional_and_discovers_new_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let mut preview = preview(dir.path());
        let plugin = dir.path().join("plugins/preview-test");
        std::fs::create_dir_all(plugin.join("ui")).unwrap();
        let manifest = plugin.join("plugin.json");
        std::fs::write(
            &manifest,
            r#"{"name":"preview-test","version":"1.0.0","depends":{"ui":"*"}}"#,
        )
        .unwrap();
        let source = plugin.join("ui/init.lua");
        std::fs::write(&source, r#"rb.ui.panel.replace('statusline', {render = function() return {kind='text',text='plugin-layout'} end})"#).unwrap();
        preview.reload();
        assert!(preview.error.is_none(), "{:?}", preview.error);
        assert!(screen(&mut preview).contains("plugin-layout"));
        std::fs::write(&source, "error('broken-plugin')").unwrap();
        let initial = Preview::new(
            dir.path().to_owned(),
            crate::lua::test_support::bundle(),
            None,
        );
        assert!(initial.err().unwrap().to_string().contains("broken-plugin"));
        preview.reload();
        assert!(preview.error.as_deref().unwrap().contains("broken-plugin"));
        assert!(screen(&mut preview).contains("plugin-layout"));
        std::fs::write(&manifest, "not json").unwrap();
        preview.reload();
        assert!(preview.error.is_some());
        assert!(screen(&mut preview).contains("plugin-layout"));
        std::fs::remove_dir_all(plugin).unwrap();
        preview.reload();
        assert!(preview.error.is_none());
        assert!(!screen(&mut preview).contains("plugin-layout"));
    }

    #[tokio::test]
    async fn read_only_input_render_and_reload_never_send_behavior_or_apply_effects() {
        let dir = tempfile::tempdir().unwrap();
        write_config(
            &dir.path().join("init.lua"),
            r#"
            assert(rb.ui.clipboard.copy('must not reach the clipboard') == false)
            rb.ui.input.set('must not become input')
            rb.ui.input.submit()
            rb.ui.action.run('quit')
            rb.ui.request('preview-test', 'must-not-send', {})
            rb.ui.panel.replace('statusline', {render = function()
                rb.ui.input.submit()
                rb.ui.request('preview-test', 'render-must-not-send', {})
                return {kind='text',text='safe-preview'}
            end})
        "#,
        );
        let mut preview = preview(dir.path());
        for code in [
            KeyCode::Enter,
            KeyCode::Char('/'),
            KeyCode::Char('x'),
            KeyCode::F(5),
        ] {
            assert!(
                !preview
                    .event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
                    .await
                    .unwrap()
            );
        }
        assert!(
            !preview
                .event(Event::Paste("/new\nrun this".into()))
                .await
                .unwrap()
        );
        preview
            .event(Event::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)))
            .await
            .unwrap();
        assert_eq!(preview.ui.rt.surface.scroll_offsets["transcript"], 1);
        preview.event(Event::Resize(100, 30)).await.unwrap();
        for _ in 0..3 {
            assert!(screen(&mut preview).contains("safe-preview"));
            assert!(preview.ui.rt.lua.registries.effects.is_empty());
            preview.reload();
            assert!(preview.error.is_none());
        }
        assert!(preview.ui.rt.surface.input.text.is_empty());
        assert!(preview.ui.sent().is_empty());
        assert!(
            preview
                .event(Event::Key(KeyEvent::new(
                    KeyCode::Char('q'),
                    KeyModifiers::NONE
                )))
                .await
                .unwrap()
        );
        assert!(
            preview
                .event(Event::Key(KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL
                )))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn preview_fires_ready_on_start_and_reload_without_sending_requests() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("init.lua");
        let source = r#"
            rb.ui.on('ui.ready', function()
                rb.ui.panel.replace('statusline', { render = function()
                    return {kind='text', text='initial-ready'}
                end })
                rb.ui.input.submit()
            end)
        "#;
        write_config(&config, source);
        let mut preview = preview(dir.path());
        assert!(screen(&mut preview).contains("initial-ready"));
        write_config(&config, &source.replace("initial-ready", "reloaded-ready"));
        preview.reload();
        assert!(screen(&mut preview).contains("reloaded-ready"));
        assert!(preview.ui.sent().is_empty());
    }

    #[tokio::test]
    async fn explicit_empty_transcript_does_not_become_demo() {
        let dir = tempfile::tempdir().unwrap();
        let preview = Preview::new(
            dir.path().to_owned(),
            crate::lua::test_support::bundle(),
            Some(Vec::new()),
        )
        .unwrap();
        assert!(preview.ui.rt.snapshot.transcript.messages.is_empty());
    }
}
