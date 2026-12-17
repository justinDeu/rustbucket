use super::*;
use crate::keymap::{KeyChord, KeyResolution};

fn make_host() -> UiLuaHost {
    UiLuaHost::new().expect("UiLuaHost::new ok")
}

// A host whose per-render wall-clock budget is generous. The default 8ms
// deadline is measured across the ctx marshalling that `call_panel_render` does
// before invoking the panel, so a large-history ctx can trip it under parallel
// test load — a timing artifact, not a rendering fault. The #68 cache tests
// drive large histories on purpose, so they opt out of that deadline.
fn make_host_untimed() -> UiLuaHost {
    UiLuaHost::new()
        .expect("UiLuaHost::new ok")
        .with_budget(UiLuaBudget {
            panel_render_ms: 60_000,
            ..UiLuaBudget::default()
        })
}

/// The renderer of the transcript panel, and the transcript built whole in
/// the first render. The product builds a cold history in wall-clock slices
/// of 20 ms, so a test that renders once and reads the result would read the
/// loading placeholder whenever its first render is slow (a cold process
/// before another test warmed the highlighter). The tests of the slicing
/// itself run on a clock of their own (`history_loading_tests`).
fn transcript_renderer_id(host: &UiLuaHost) -> String {
    host.lua
        .load("rb.ui.history_slice_ms = rb.ui.history_slice_ms or math.huge")
        .exec()
        .expect("transcript built in one render");
    let panels = host.registries.panels.lock().unwrap();
    panels
        .get("transcript")
        .and_then(|panel| panel.renderer_id.clone())
        .expect("transcript panel renderer")
}

fn input_renderer_id(host: &UiLuaHost) -> String {
    let panels = host.registries.panels.lock().unwrap();
    panels
        .get("input")
        .and_then(|panel| panel.renderer_id.clone())
        .expect("input panel renderer")
}

fn team_messages_renderer_id(host: &UiLuaHost) -> String {
    let panels = host.registries.panels.lock().unwrap();
    panels
        .get("team_messages")
        .and_then(|panel| panel.renderer_id.clone())
        .expect("team_messages panel renderer")
}

#[test]
fn stdlib_registers_required_panels() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let panels = host.registries.panels.lock().unwrap();
    for id in &[
        "transcript",
        "input",
        "statusline",
        "run_progress",
        "team_messages",
        "pipeline_progress",
        "shared_context",
    ] {
        assert!(panels.get(id).is_some(), "panel '{id}' must be registered");
    }
}

#[test]
fn focus_layout_keeps_the_optional_config_hint_above_input() {
    use ratatui::layout::Rect;

    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let layouts = host.registries.layouts.lock().unwrap();
    let rects = layouts
        .solve("focus", Rect::new(0, 0, 80, 24))
        .expect("focus solves");

    let mut keys: Vec<&String> = rects.keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["config_hint", "input", "transcript"],
        "the hint collapses at measurement time, no statusline"
    );

    let transcript = rects["transcript"];
    let input = rects["input"];
    assert_eq!(rects["config_hint"].bottom(), input.y);
    // Input sits at the bottom, full width, one text row and its frame when
    // empty (no measurement here); transcript fills the rest above it.
    assert_eq!(input.height, 3, "input keeps its declared height");
    assert_eq!(input.width, 80, "input spans the full width");
    assert!(
        transcript.y < input.y,
        "transcript renders above input: {transcript:?} vs {input:?}"
    );
}

#[test]
fn add_dir_command_sends_add_dir_with_the_whole_argument() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let result = host
        .call_command(
            "command.add-dir.run",
            serde_json::json!({ "session_id": "s1", "args": ["~/my dir"] }),
        )
        .expect("add-dir command");
    let CommandResult::Ipc(value) = result else {
        panic!("expected IPC command result, got {result:?}");
    };
    match serde_json::from_value::<rb_ipc::ClientRequest>(value)
        .expect("decodes as a ClientRequest")
    {
        rb_ipc::ClientRequest::AddDir { session_id, path } => {
            assert_eq!(session_id, "s1");
            assert_eq!(path, "~/my dir");
        }
        other => panic!("expected AddDir, got {other:?}"),
    }
}

#[test]
fn stdlib_registers_required_commands() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let commands = host.registries.commands.lock().unwrap();
    // Every command the help/ui advertises must resolve. Includes aliases,
    // which `get` resolves to their canonical command. This is the guard
    // against the "advertised but never registered" dead-command class.
    for name in &[
        "help",
        "model",
        "models", // alias of model
        "mode",
        "modes", // alias of mode
        "agents",
        "prompt",
        "sessions",
        "resume", // alias of sessions
        "rename",
        "export",
        "new",
        "exit",
        "skills",
        "permissions",
        "allows", // alias of permissions
        "reload",
        "trust",
        "mouse",
    ] {
        assert!(
            commands.get(name).is_some(),
            "command '{name}' must be registered"
        );
    }
}

#[test]
fn provider_switch_command_is_removed() {
    // Issue #88: /model is the sole switching surface. The old /provider
    // switch command is gone; /providers (registration/auth) remains.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let commands = host.registries.commands.lock().unwrap();
    assert!(
        commands.get("provider").is_none(),
        "/provider must no longer be registered"
    );
    assert!(
        commands.get("providers").is_some(),
        "/providers must stay registered"
    );
}

#[test]
fn hstack_parses_per_child_constraints_from_lua() {
    use crate::render_tree::StackConstraint;
    let host = make_host();
    let value: mlua::Value = host
        .lua
        .load(
            r#"
            return {
                kind = "hstack",
                gap = 1,
                constraints = { "fixed:12", "grow:2", "percent:30" },
                children = {
                    { kind = "text", text = "a" },
                    { kind = "text", text = "b" },
                    { kind = "text", text = "c" },
                },
            }
            "#,
        )
        .eval()
        .expect("eval hstack table");

    let node = render_node_from_lua_value(value).expect("parse render node");
    match node {
        RenderNode::HStack(stack) => {
            assert_eq!(stack.gap, 1);
            assert_eq!(stack.children.len(), 3);
            assert_eq!(
                stack.constraints,
                vec![
                    StackConstraint::Fixed(12),
                    StackConstraint::Grow(2),
                    StackConstraint::Percent(30),
                ]
            );
        }
        other => panic!("expected hstack, got {other:?}"),
    }
}

#[test]
fn hstack_without_constraints_parses_empty_from_lua() {
    let host = make_host();
    let value: mlua::Value = host
        .lua
        .load(
            r#"
            return {
                kind = "hstack",
                children = { { kind = "text", text = "a" } },
            }
            "#,
        )
        .eval()
        .expect("eval hstack table");

    let node = render_node_from_lua_value(value).expect("parse render node");
    match node {
        RenderNode::HStack(stack) => assert!(stack.constraints.is_empty()),
        other => panic!("expected hstack, got {other:?}"),
    }
}

#[test]
fn hstack_rejects_bad_constraint_string_from_lua() {
    let host = make_host();
    let value: mlua::Value = host
        .lua
        .load(
            r#"
            return {
                kind = "hstack",
                constraints = { "bogus:1" },
                children = { { kind = "text", text = "a" } },
            }
            "#,
        )
        .eval()
        .expect("eval hstack table");

    let err = render_node_from_lua_value(value).expect_err("bad constraint must error");
    assert!(
        err.to_string().contains("bogus"),
        "error should name the bad constraint: {err}"
    );
}

#[test]
fn panel_group_parses_from_lua_spec() {
    let host = make_host();
    host.lua
        .load(
            r#"
            rb.ui.panel.register("grouped", {
                group = "sidebar",
                render = function(_ctx) return { kind = "text", text = "x" } end,
            })
            rb.ui.panel.register("ungrouped", {
                render = function(_ctx) return { kind = "text", text = "y" } end,
            })
            "#,
        )
        .exec()
        .expect("register panels ok");
    let panels = host.registries.panels.lock().unwrap();
    assert_eq!(
        panels.get("grouped").unwrap().group.as_deref(),
        Some("sidebar")
    );
    assert_eq!(panels.get("ungrouped").unwrap().group, None);
    assert_eq!(panels.group_members("sidebar"), vec!["grouped".to_string()]);
}

#[test]
fn stdlib_sidebar_panels_declare_sidebar_group() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let panels = host.registries.panels.lock().unwrap();
    let members = panels.group_members("sidebar");
    for p in [
        "team_messages",
        "run_progress",
        "pipeline_progress",
        "shared_context",
    ] {
        assert!(
            members.contains(&p.to_string()),
            "stdlib panel '{p}' must declare the sidebar group (got {members:?})"
        );
    }
}

/// `rb.ui.keymap.set` takes a Lua function as the action at any time — at
/// load or from a callback long after it — and an `unset` (or a re-`set`)
/// releases the stored function, so a panel that rebinds leaks no registry
/// refs. `kit.panel`'s rebind depends on both.
#[test]
fn keymap_set_binds_a_function_after_load_and_unset_releases_it() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let _ = host.freeze();

    let chord = KeyChord {
        key: "f7".to_string(),
        ctrl: false,
        alt: false,
        shift: false,
    };
    let run = |chunk: &str| {
        let root = rb_lua::Root::new(rb_lua::Owner::User, "user:callback");
        host.vm
            .with_root(root, || host.lua.load(chunk).exec())
            .expect("chunk runs")
    };

    // After the load, in a callback's root: the function binds.
    run(r#"rb.ui.keymap.set("insert", "<F7>", function(ctx)
        return { kind = "ui_action", action = "noop" }
    end, { context = "rebind_panel", desc = "a test key" })"#);
    let id = match host.registries.keymaps.lock().unwrap().resolve(
        "insert",
        Some("rebind_panel"),
        std::slice::from_ref(&chord),
    ) {
        KeyResolution::Match(binding) => match binding.action {
            UiAction::LuaCallback { callback_id } => callback_id,
            other => panic!("expected a Lua callback, got {other:?}"),
        },
        other => panic!("<F7> did not resolve: {other:?}"),
    };
    assert!(
        host.registries.callbacks.lock().unwrap().contains(&id),
        "the function is kept under {id}"
    );

    // It fires.
    match host.call_command(&id, serde_json::json!({})) {
        Ok(CommandResult::UiAction(action)) => assert_eq!(action, "noop"),
        other => panic!("the bound function did not fire: {other:?}"),
    }

    // A re-set with another function releases the first.
    run(r#"rb.ui.keymap.set("insert", "<F7>", function(ctx)
        return "f7 again"
    end, { context = "rebind_panel" })"#);
    assert!(
        !host.registries.callbacks.lock().unwrap().contains(&id),
        "a re-set releases the earlier function"
    );

    // The unset drops the binding and releases the function with it.
    run(r#"rb.ui.keymap.unset("insert", "<F7>", { context = "rebind_panel" })"#);
    assert!(
        !host.registries.callbacks.lock().unwrap().contains(&id),
        "the unset releases the re-set function"
    );
    assert!(!matches!(
        host.registries
            .keymaps
            .lock()
            .unwrap()
            .resolve("insert", Some("rebind_panel"), &[chord]),
        KeyResolution::Match(_)
    ));
}

#[test]
fn stdlib_normal_mode_page_keys_scroll_transcript() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let keymaps = host.registries.keymaps.lock().unwrap();
    for (key, pages) in [("pagedown", -1i16), ("pageup", 1i16)] {
        let chord = KeyChord {
            key: key.to_string(),
            ctrl: false,
            alt: false,
            shift: false,
        };
        match keymaps.resolve("normal", None, &[chord]) {
            KeyResolution::Match(binding) => {
                assert!(
                    matches!(
                        &binding.action,
                        UiAction::Page { panel, pages: p } if panel == "transcript" && *p == pages
                    ),
                    "normal-mode {key} should page the transcript, got {:?}",
                    binding.action
                );
            }
            other => panic!("normal-mode {key} did not resolve: {other:?}"),
        }
    }
}

#[test]
fn stdlib_ctrl_p_opens_command_palette() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let keymaps = host.registries.keymaps.lock().unwrap();
    let chord = KeyChord {
        key: "p".to_string(),
        ctrl: true,
        alt: false,
        shift: false,
    };
    match keymaps.resolve("insert", None, &[chord]) {
        KeyResolution::Match(binding) => {
            assert!(
                matches!(binding.action, UiAction::CommandPalette),
                "ctrl-p should open the command palette, got {:?}",
                binding.action
            );
        }
        other => panic!("expected ctrl-p keymap match, got {other:?}"),
    }
}

/// Every theme the stdlib ships. A theme added to the stdlib belongs here.
const BUNDLED_THEMES: [&str; 29] = [
    "rustbucket",
    "ayu-dark",
    "ayu-light",
    "ayu-mirage",
    "catppuccin-latte",
    "catppuccin-mocha",
    "cobalt2",
    "dark-plus",
    "dracula",
    "everforest-dark",
    "github-dark",
    "github-light",
    "gruvbox-dark",
    "gruvbox-light",
    "kanagawa-dragon",
    "material-palenight",
    "monokai",
    "monokai-spectrum",
    "night-owl",
    "nord",
    "oceanic-next",
    "one-dark",
    "one-light",
    "operator-mono-dark",
    "rose-pine",
    "solarized-dark",
    "solarized-light",
    "tokyo-night",
    "tomorrow-night",
];

#[test]
fn stdlib_registers_themes() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let themes = host.registries.themes.lock().unwrap();
    for id in BUNDLED_THEMES {
        assert!(themes.get(id).is_some(), "{id} theme must be registered");
    }
    assert_eq!(
        themes.theme_ids().count(),
        BUNDLED_THEMES.len(),
        "a theme the stdlib registers is missing from BUNDLED_THEMES"
    );
}

/// The palette keys the default groups use (`runtime/ui/lua/rb/ui/hl/base.lua`).
const PALETTE_KEYS: [&str; 30] = [
    "bg_dim",
    "bg_alt",
    "bg",
    "bg_raised",
    "bg_highlight",
    "selection_bg",
    "selection_fg",
    "border_dim",
    "border",
    "fg_dim",
    "fg_alt",
    "fg",
    "cursor",
    "red",
    "orange",
    "yellow",
    "green",
    "teal",
    "cyan",
    "blue",
    "purple",
    "accent",
    "ok",
    "warn",
    "err",
    "info",
    "ok_bg",
    "warn_bg",
    "err_bg",
    "info_bg",
];

#[test]
fn every_bundled_theme_defines_the_palette_keys_and_resolves_every_group() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let mut themes = host.registries.themes.lock().unwrap();
    for id in BUNDLED_THEMES {
        let theme = themes
            .get(id)
            .unwrap_or_else(|| panic!("missing theme {id}"));
        for key in PALETTE_KEYS {
            assert!(
                theme.palette_get(key).is_some(),
                "{id} lacks palette key {key}"
            );
        }
        themes.set_active(id).unwrap();
        for name in themes.hl_names() {
            themes.to_ratatui_style(&name);
        }
        let reports = themes.take_reports();
        assert!(reports.is_empty(), "{id}: {reports:?}");
    }
}

#[test]
fn stdlib_validates_clean() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    host.validate_registries()
        .expect("validate_registries must succeed for the stdlib");
}

#[test]
fn set_theme_errors_for_unknown_theme() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let result = host
        .lua
        .load(r#"rb.ui.theme.set_theme("nonexistent")"#)
        .exec();
    assert!(result.is_err(), "set_theme must error for unknown theme");
}

#[test]
fn a_command_name_an_equal_rank_claimant_holds_is_shadowed_not_refused() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    // `help` is held by the bundled ui. A second bundled-rank claimant
    // does not raise and does not take it: the first in load order holds.
    host.lua
        .load(
            r#"
                rb.ui.command.register("help", {
                    description = "duplicate help",
                    run = function(ctx) end,
                })
            "#,
        )
        .exec()
        .expect("a taken name is not an error");
    let kept = host
        .registries
        .commands
        .lock()
        .unwrap()
        .get("help")
        .map(|spec| spec.description.clone())
        .unwrap();
    assert_ne!(kept, "duplicate help");
    let warnings = host.freeze();
    assert!(
        warnings
            .iter()
            .any(|w| w.message.starts_with("command help:")),
        "{warnings:?}"
    );
}

#[test]
fn the_users_command_takes_a_name_from_a_plugin_and_the_plugin_keeps_running() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let user = rb_lua::Root::new(rb_lua::Owner::User, "user:init.lua");
    let _window = host.vm.open_registration(rb_lua::Owner::User);
    host.vm
        .with_root(user, || {
            host.lua
                .load(
                    r#"rb.ui.command.register("help", {
                        description = "mine", run = function(ctx) end })"#,
                )
                .exec()
        })
        .expect("loads");
    let description = host
        .registries
        .commands
        .lock()
        .unwrap()
        .get("help")
        .map(|spec| spec.description.clone())
        .unwrap();
    assert_eq!(description, "mine");
    // The bundled default the user took is not worth a warning.
    assert!(
        !host
            .freeze()
            .iter()
            .any(|w| w.message.starts_with("command help:"))
    );
}

#[test]
fn a_command_chooses_what_it_does_during_a_turn() {
    use crate::commands::DuringTurn;
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    host.lua
        .load(
            r#"
                rb.ui.command.register("quiet", {
                    during_turn = "run",
                    run = function(ctx) end,
                })
                rb.ui.command.register("later", {
                    during_turn = "queue",
                    run = function(ctx) end,
                })
                rb.ui.command.register("either", {
                    during_turn = function(ctx)
                        return #ctx.args == 0 and "run" or "queue"
                    end,
                    run = function(ctx) end,
                })
                rb.ui.command.register("plain", { run = function(ctx) end })
            "#,
        )
        .exec()
        .expect("registration ok");

    let commands = host.registries.commands.lock().unwrap();
    let during = |name: &str| commands.get(name).unwrap().during_turn.clone();
    assert_eq!(during("quiet"), DuringTurn::Run);
    assert_eq!(during("later"), DuringTurn::Queue);
    assert_eq!(during("plain"), DuringTurn::Queue);
    assert!(matches!(during("either"), DuringTurn::Decide(_)));
    // The stdlib marks what only opens local UI.
    assert_eq!(during("jobs"), DuringTurn::Run);
    assert_eq!(during("sessions"), DuringTurn::Run);
    assert_eq!(during("help"), DuringTurn::Run);
    assert_eq!(during("exit"), DuringTurn::Run);
    // Both open a picker. The daemon says no to the change while a turn runs.
    assert_eq!(during("rewind"), DuringTurn::Run);
    assert_eq!(during("fork"), DuringTurn::Run);
    // A new session leaves the old one to resume, so nothing waits for the turn.
    assert_eq!(during("new"), DuringTurn::Run);
    assert!(
        commands.get("compact").is_none(),
        "compact is a command of the daemon, listed by its roster"
    );
    assert_eq!(commands.get("quit").unwrap().name, "exit");
    assert_eq!(commands.get("clear").unwrap().name, "new");
}

/// Every command of the stdlib and what it does while a turn runs. The
/// table is the audit: a command that needs the session's record, which a
/// turn holds, queues. The rest runs at once: it opens local UI, reads what
/// the client has, or asks the daemon for something it applies without the
/// turn's slot or at the next turn. `/rewind`, `/undo`, `/redo`, `/fork` and
/// `/new` run too, and the daemon refuses the change with a notice.
#[test]
fn the_stdlib_commands_run_during_a_turn_but_the_ones_that_need_the_session() {
    use crate::commands::DuringTurn;
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let commands = host.registries.commands.lock().unwrap();
    let queued = ["add-dir"];
    let run = [
        "help",
        "model",
        "effort",
        "usage",
        "providers",
        "mode",
        "permissions",
        "reload",
        "config",
        "trust",
        "selfdev",
        "monitor",
        "swap",
        "agents",
        "prompt",
        "theme",
        "highlight",
        "status",
        "context",
        "cost",
        "keys",
        "messages",
        "copy",
        "reconnect",
        "restart",
        "restart-daemon",
        "layout",
        "mouse",
        "exit",
        "skills",
        "sessions",
        "rename",
        "export",
        "new",
        "rewind",
        "undo",
        "redo",
        "fork",
        "inspect",
        "jobs",
        "mcp",
    ];
    for name in queued {
        let spec = commands.get(name).unwrap_or_else(|| panic!("no /{name}"));
        assert_eq!(spec.during_turn, DuringTurn::Queue, "/{name}");
    }
    for name in run {
        let spec = commands.get(name).unwrap_or_else(|| panic!("no /{name}"));
        assert_eq!(spec.during_turn, DuringTurn::Run, "/{name}");
    }
}

#[test]
fn a_command_names_its_group_and_whether_it_shows_only_offline() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    host.lua
        .load(
            r#"
                rb.ui.command.register("filed", {
                    group = "Tools", offline_only = true, run = function(ctx) end,
                })
                rb.ui.command.register("loose", { run = function(ctx) end })
            "#,
        )
        .exec()
        .expect("registration ok");
    let commands = host.registries.commands.lock().unwrap();
    let filed = commands.get("filed").unwrap();
    assert_eq!(filed.group.as_deref(), Some("Tools"));
    assert!(filed.offline_only);
    let loose = commands.get("loose").unwrap();
    assert_eq!(loose.group, None);
    assert!(!loose.offline_only);
    // The shipped commands are grouped, and only /reconnect waits for a drop.
    assert_eq!(
        commands.get("rename").unwrap().group.as_deref(),
        Some("Session")
    );
    assert!(commands.get("reconnect").unwrap().offline_only);
    assert!(!commands.get("exit").unwrap().offline_only);
    assert_eq!(commands.get("rename").unwrap().usage(), "/rename <title>");
}

#[test]
fn a_bad_during_turn_is_refused_at_registration() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    for bad in [r#""sometimes""#, "true", "7"] {
        let result = host
            .lua
            .load(format!(
                r#"rb.ui.command.register("odd", {{ during_turn = {bad}, run = function(ctx) end }})"#
            ))
            .exec();
        let err = result.expect_err(bad).to_string();
        assert!(err.contains("during_turn"), "{bad}: {err}");
    }
}

#[test]
fn renderer_render_tree_is_validated() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    // Register a renderer that returns an oversized output.
    host.lua
        .load(
            r#"
                rb.ui.renderer.register("test.bad", {
                    render = function(block, ctx)
                        return { kind = "text", text = string.rep("x", 100000) }
                    end,
                })
            "#,
        )
        .exec()
        .expect("registration ok");

    // Load should not fail (validation runs at call time, not registration).
    // Calling the renderer should reject the oversized output.
    let result = host.call_renderer(
        "renderer.test.bad.render",
        serde_json::json!({}),
        serde_json::json!({}),
    );
    assert!(
        result.is_err(),
        "oversized renderer output must be rejected"
    );
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("bytes") || msg.contains("budget") || msg.contains("text"),
        "error must mention text/bytes/budget: {msg}"
    );
}

#[test]
fn statusline_render_helper_composes_registered_segments() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let rendered: Value = host
        .lua
        .load(
            r#"
                return rb.ui.statusline.render("default", {
                  mode = "normal",
                  provider = "openai",
                  model = "gpt-test",
                  permission_mode = "regular",
                  diagnostics = { errors = 1, warnings = 2 },
                  status = "ready",
                })
            "#,
        )
        .eval()
        .expect("statusline render ok");

    let node = render_node_from_lua_value(rendered).expect("render node ok");
    match node {
        RenderNode::HStack(stack) => {
            assert!(
                !stack.children.is_empty(),
                "statusline render must produce hstack children"
            );
        }
        other => panic!("expected hstack node, got {other:?}"),
    }
}

#[test]
fn render_callback_ipc_stub_returns_ipc_result() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    // Register a command whose run body calls ctx.ipc.request.
    host.lua
        .load(
            r#"
                rb.ui.command.register("test-ipc-cmd", {
                    description = "test",
                    run = function(ctx)
                        return ctx.ipc.request("TestOp", { foo = "bar" })
                    end,
                })
            "#,
        )
        .exec()
        .expect("register ok");

    let result = host
        .call_command(
            "command.test-ipc-cmd.run",
            serde_json::json!({ "session_id": "s1" }),
        )
        .expect("call_command ok");

    assert!(
        matches!(result, CommandResult::Ipc(_)),
        "ctx.ipc.request must produce CommandResult::Ipc, got: {result:?}"
    );
    if let CommandResult::Ipc(v) = result {
        assert_eq!(v["TestOp"]["foo"], "bar");
    }
}

#[test]
fn validate_registries_rejects_unknown_layout_panel() {
    let host = make_host();
    host.lua
        .load(
            r#"
                rb.ui.layout.register("bad", {
                  root = {
                    direction = "vertical",
                    children = {
                      { panel = "missing_panel", grow = 1 },
                    },
                  },
                })
            "#,
        )
        .exec()
        .expect("layout register ok");

    let err = host
        .validate_registries()
        .expect_err("missing panel layout must fail validation");
    assert!(err.to_string().contains("missing_panel"));
}

#[test]
fn action_from_string_maps_transcript_top_and_bottom() {
    match action_from_string("transcript.scroll_top") {
        UiAction::Scroll { panel, rows } => {
            assert_eq!(panel, "transcript");
            assert_eq!(rows, i16::MAX);
        }
        other => panic!("unexpected top action: {other:?}"),
    }

    match action_from_string("transcript.scroll_bottom") {
        UiAction::Scroll { panel, rows } => {
            assert_eq!(panel, "transcript");
            assert_eq!(rows, i16::MIN);
        }
        other => panic!("unexpected bottom action: {other:?}"),
    }
}

#[test]
fn action_from_string_maps_mouse_actions() {
    // Bindable from a keymap: rb.ui.keymap.set("insert", "<F2>", "mouse.toggle").
    assert!(matches!(
        action_from_string("mouse.toggle"),
        UiAction::SetMouseCapture { enabled: None }
    ));
    assert!(matches!(
        action_from_string("mouse.on"),
        UiAction::SetMouseCapture {
            enabled: Some(true)
        }
    ));
    assert!(matches!(
        action_from_string("mouse.off"),
        UiAction::SetMouseCapture {
            enabled: Some(false)
        }
    ));
}

#[test]
fn mouse_option_is_on_by_default_and_set_from_lua() {
    let host = make_host();
    let wanted = || host.registries.options.lock().unwrap().mouse;
    assert!(wanted(), "mouse capture is on unless config turns it off");

    host.lua.load("rb.ui.mouse.disable()").exec().unwrap();
    assert!(!wanted());
    assert!(
        !host
            .lua
            .load("return rb.ui.mouse.enabled()")
            .eval::<bool>()
            .unwrap()
    );

    host.lua.load("rb.ui.mouse.enable()").exec().unwrap();
    assert!(wanted());
    assert!(
        host.lua
            .load("return rb.ui.mouse.enabled()")
            .eval::<bool>()
            .unwrap()
    );
}

#[test]
fn action_from_string_resolves_nav_actions_not_generic_mode() {
    // Regression: `mode.normal_enter` must map to EnterNormalMode, NOT the
    // generic `mode.` -> SetMode{"normal_enter"} arm. This is the path Lua
    // keymaps actually take.
    assert!(matches!(
        action_from_string("mode.normal_enter"),
        UiAction::EnterNormalMode
    ));
    assert!(matches!(
        action_from_string("mode.insert_return"),
        UiAction::ReturnToInsert
    ));
    assert!(matches!(
        action_from_string("transcript.cursor_next"),
        UiAction::TranscriptCursor { delta: 1 }
    ));
    assert!(matches!(
        action_from_string("transcript.cursor_prev"),
        UiAction::TranscriptCursor { delta: -1 }
    ));
    assert!(matches!(
        action_from_string("transcript.cursor_last"),
        UiAction::TranscriptCursorTo { last: true }
    ));
    assert!(matches!(
        action_from_string("transcript.toggle_fold"),
        UiAction::ToggleFold
    ));
    assert!(matches!(
        action_from_string("transcript.open_all_folds"),
        UiAction::SetAllFolds { open: true }
    ));
    assert!(matches!(
        action_from_string("transcript.close_all_folds"),
        UiAction::SetAllFolds { open: false }
    ));
    assert!(matches!(
        action_from_string("transcript.thinking_toggle"),
        UiAction::ToggleThinking
    ));
    // A genuine permission-mode action still falls through to SetMode.
    assert!(matches!(
        action_from_string("mode.plan"),
        UiAction::SetMode { .. }
    ));
}

#[test]
fn statusline_handles_tui_snapshot_shape() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let rendered: Value = host
        .lua
        .load(
            r#"
                return rb.ui.statusline.render("default", {
                  ui = { mode = "insert" },
                  working_dir = "/repo",
                  provider = { current = "anthropic" },
                  model = { current = "claude-sonnet" },
                  permission = { current_mode = "regular" },
                  usage = { session_total_tokens = 1234 },
                  teams = { by_id = { alpha = { id = "alpha" } }, messages = {} },
                  pipelines = { active_count = 2 },
                  transcript = { scroll_pct = 0.5 },
                  diagnostics = {},
                })
            "#,
        )
        .eval()
        .expect("statusline render ok");

    let text = collect_text(&render_node_from_lua_value(rendered).expect("render node ok"));
    assert!(
        !text.contains("anthropic"),
        "provider is not in the default statusline: {text}"
    );
    assert!(
        text.contains("claude-sonnet"),
        "model missing from statusline: {text}"
    );
    assert!(
        text.contains("regular"),
        "permission mode missing from statusline: {text}"
    );
}

#[test]
fn statusline_leaves_the_reasoning_effort_out_of_the_model_segment() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let rendered: Value = host
        .lua
        .load(
            r#"
                return rb.ui.statusline.render("default", {
                  ui = { mode = "insert" },
                  provider = { current = "openai-chatgpt" },
                  model = { current = "gpt-5.4", reasoning_effort = "high" },
                  permission = { current_mode = "regular" },
                  usage = {},
                  teams = { by_id = {}, messages = {} },
                  pipelines = {},
                  transcript = {},
                  diagnostics = {},
                })
            "#,
        )
        .eval()
        .expect("statusline render ok");
    let text = collect_text(&render_node_from_lua_value(rendered).expect("render node ok"));
    assert!(text.contains("gpt-5.4"), "{text}");
    assert!(!text.contains("high"), "{text}");
}

/// `/effort high` sends a typed `SetReasoningEffort` request.
#[test]
fn effort_command_sends_set_reasoning_effort() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let result = host
        .call_command(
            "command.effort.run",
            serde_json::json!({ "session_id": "s1", "args": ["HIGH"] }),
        )
        .expect("call effort command");
    let CommandResult::Ipc(value) = result else {
        panic!("expected IPC command result, got {result:?}");
    };
    let request = serde_json::from_value::<rb_ipc::ClientRequest>(value)
        .expect("Lua IPC result should decode as ClientRequest");
    match request {
        rb_ipc::ClientRequest::SetReasoningEffort { session_id, effort } => {
            assert_eq!(session_id, "s1");
            assert_eq!(effort, rb_ipc::ReasoningEffort::High);
        }
        other => panic!("expected SetReasoningEffort, got {other:?}"),
    }
}

fn session_command_request(command: &str, args: serde_json::Value) -> rb_ipc::ClientRequest {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let result = host
        .call_command(
            &format!("command.{command}.run"),
            serde_json::json!({ "session_id": "s1", "args": args }),
        )
        .expect("call command");
    let CommandResult::Ipc(value) = result else {
        panic!("expected IPC command result, got {result:?}");
    };
    serde_json::from_value(value).expect("Lua IPC result should decode as ClientRequest")
}

/// `/rename` takes every word after it as the title.
#[test]
fn rename_command_sends_the_whole_title() {
    match session_command_request("rename", serde_json::json!(["Release prep for v2"])) {
        rb_ipc::ClientRequest::RenameSession { session_id, title } => {
            assert_eq!(session_id, "s1");
            assert_eq!(title, "Release prep for v2");
        }
        other => panic!("expected RenameSession, got {other:?}"),
    }
}

/// `/export markdown` has no path and leaves naming to the daemon.
#[test]
fn export_command_without_a_path_sends_none() {
    match session_command_request("export", serde_json::json!(["markdown"])) {
        rb_ipc::ClientRequest::ExportSession {
            session_id, path, ..
        } => {
            assert_eq!(session_id, "s1");
            assert_eq!(path, None);
        }
        other => panic!("expected ExportSession, got {other:?}"),
    }
}

/// `jsonl` as the first word picks the format and is not part of the path.
#[test]
fn export_command_takes_a_format_word_first() {
    use rb_schema::session::ExportFormat;
    let request = |args| match session_command_request("export", args) {
        rb_ipc::ClientRequest::ExportSession { path, format, .. } => (path, format),
        other => panic!("expected ExportSession, got {other:?}"),
    };
    assert_eq!(
        request(serde_json::json!(["jsonl"])),
        (None, ExportFormat::Jsonl)
    );
    assert_eq!(
        request(serde_json::json!(["jsonl out dir/x.jsonl"])),
        (Some("out dir/x.jsonl".to_string()), ExportFormat::Jsonl)
    );
    assert_eq!(
        request(serde_json::json!(["markdown notes.md"])),
        (Some("notes.md".to_string()), ExportFormat::Markdown)
    );
    // A path that ends in .jsonl means JSON lines when no word said so.
    assert_eq!(
        request(serde_json::json!(["data/chat.jsonl"])),
        (Some("data/chat.jsonl".to_string()), ExportFormat::Jsonl)
    );
    assert_eq!(
        request(serde_json::json!(["notes/out.md"])),
        (Some("notes/out.md".to_string()), ExportFormat::Markdown)
    );
}

#[test]
fn input_panel_uses_available_height_for_multiline_text() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 5 },
                "mode": "insert",
                "input": {
                    "text": "one\ntwo\nthree",
                    "cursor": "one\ntwo\nthree".len(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("❯ one"),
        "first input line should remain visible: {text}"
    );
    assert!(
        text.contains("  two"),
        "second input line should remain visible: {text}"
    );
    assert!(
        text.contains("  three"),
        "third input line should remain visible: {text}"
    );
    assert!(
        !text.contains("shift-enter"),
        "input hints belong in the card footer, not as a body row: {text}"
    );
}

#[test]
fn input_panel_wraps_long_line_to_fit_width() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // "abcdefghijklmnopqrstuvwxyz" is 26 chars. With width 20 the card
    // inner width is 18, minus the two-cell prompt and one cursor reserve leaves 15 chars per line.
    // So we expect two visual lines of wrapped text.
    let long_text = "abcdefghijklmnopqrstuvwxyz";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 20, "height": 7 },
                "mode": "insert",
                "input": {
                    "text": long_text,
                    "cursor": long_text.len(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    // The text should be split across multiple visual lines (not a single
    // line that runs off-screen). The first line should start with the
    // prompt and contain the first portion of the text.
    assert!(
        text.contains("❯ abcdefghijklmno"),
        "first wrapped segment should be present: {text}"
    );
    assert!(
        text.contains("  pqrstuvwxyz"),
        "second wrapped segment should be present: {text}"
    );
}

#[test]
fn input_panel_exact_width_cursor_stays_inside_symmetric_borders() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let render_state = |text: &str| {
        host.call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "x": 10, "y": 5, "width": 20, "height": 5 },
                "mode": "insert",
                "input": { "text": text, "cursor": text.len() },
                "state": {},
            }),
        )
        .expect("input render ok");
        let state = host
            .lua
            .load(r#"return rb.ui.state.get_panel("input")"#)
            .eval::<Value>()
            .expect("panel state");
        lua_value_to_json_serde(state).expect("json state")
    };

    let empty = render_state("");
    assert_eq!(
        empty["cursor_x"], 13,
        "left border x=10, prompt x=11, space x=12, cursor x=13"
    );

    // Fifteen cells exactly fill the usable text width. The cursor belongs at
    // x=28, still one cell inside the right border at x=29.
    let full = render_state("abcdefghijklmno");
    assert_eq!(full["content_width"], 15);
    assert_eq!(
        full["cursor_x"], 28,
        "cursor must not overwrite right border"
    );
    assert!(full["cursor_x"].as_u64().unwrap() < 29);

    // One more character wraps, keeping the cursor on the next visual row.
    let wrapped = render_state("abcdefghijklmnop");
    assert_eq!(wrapped["cursor_x"], 14);
    assert_eq!(wrapped["cursor_y"], 7);
}

#[test]
fn input_panel_wraps_at_word_boundaries() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // "hello world foo bar" — with a narrow width, should break at spaces.
    let word_text = "hello world foo bar";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 16, "height": 7 },
                "mode": "insert",
                "input": {
                    "text": word_text,
                    "cursor": word_text.len(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    // Word wrapping should prefer breaking at spaces.
    assert!(
        text.contains("❯ hello world"),
        "first segment should contain first words: {text}"
    );
    assert!(
        text.contains("  foo bar"),
        "second segment should contain remaining words: {text}"
    );
}

/// What the input panel last published for the runtime.
fn published_input_state(host: &UiLuaHost) -> serde_json::Value {
    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("input")"#)
        .eval::<Value>()
        .expect("panel state eval");
    lua_value_to_json_serde(panel_state).expect("json conversion")
}

#[test]
fn input_panel_publishes_cursor_position_and_wrap_width() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // Width 16 leaves 11 cells of text: "hello world" / "foo bar".
    host.call_panel_render(
        &input_renderer_id(&host),
        serde_json::json!({
            "panel_id": "input",
            "area": { "width": 16, "height": 7, "x": 0, "y": 0 },
            "mode": "insert",
            "input": {
                "text": "hello world foo bar",
                "cursor": "hello world foo bar".len(),
            },
            "state": {},
        }),
    )
    .expect("input render ok");

    let json = published_input_state(&host);
    assert_eq!(json["content_width"], 11, "wrap width: {json}");
    // Border, prompt, then seven cells of "foo bar".
    assert_eq!(json["cursor_x"], 10, "cursor column: {json}");
    // Border, then the second row.
    assert_eq!(json["cursor_y"], 2, "cursor row: {json}");
}

// The runtime copies the published state every frame. It used to carry one
// entry per wrapped row of the whole buffer, text included, so a large paste
// made every frame serialize and copy megabytes.
#[test]
fn input_panel_published_state_does_not_grow_with_the_buffer() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let render = |text: &str| {
        host.call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 7, "x": 0, "y": 0 },
                "mode": "insert",
                "input": { "text": text, "cursor": text.len() },
                "state": {},
            }),
        )
        .expect("input render ok");
        published_input_state(&host)
    };

    let small = render("one line");
    let large = render(&"a line of pasted text\n".repeat(5_000));
    let keys = |state: &serde_json::Value| -> Vec<String> {
        state
            .as_object()
            .expect("state is a table")
            .keys()
            .cloned()
            .collect()
    };
    assert_eq!(
        keys(&small),
        keys(&large),
        "state shape must not depend on the buffer"
    );
    assert!(
        large.to_string().len() < 200,
        "published state grew with the buffer: {} bytes",
        large.to_string().len()
    );
}

// The cursor the panel publishes and the rows the runtime moves the cursor
// over come from the same wrap, so they agree on a sentence that wraps at
// word boundaries. (Up/Down used to jump between unrelated columns here when
// the two wrapped differently.)
#[test]
fn input_panel_sentence_repro_cursor_matches_the_native_wrap() {
    use unicode_width::UnicodeWidthStr;

    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let text = "asdasdfasdfasdfas hoi we asd doing today. more typing and more testing of wrapping here. hopefully we get this working here soon. right on mates. my fingers are crossed that this works. nope still not working and jumping from the g in that jumping to the period after mates";
    host.call_panel_render(
        &input_renderer_id(&host),
        serde_json::json!({
            "panel_id": "input",
            "area": { "width": 80, "height": 24, "x": 0, "y": 0 },
            "mode": "insert",
            "input": { "text": text, "cursor": text.len() },
            "state": {},
        }),
    )
    .expect("input render ok");

    let json = published_input_state(&host);
    let width = json["content_width"].as_u64().expect("content_width") as usize;
    let rows = crate::input_layout::wrap(text, width);
    assert!(rows.len() > 1, "the sentence must wrap at width {width}");
    let last = rows[rows.len() - 1];
    assert_eq!(
        json["cursor_y"].as_u64(),
        Some(rows.len() as u64),
        "cursor row: {json}"
    );
    assert_eq!(
        json["cursor_x"].as_u64(),
        Some(3 + text[last.start..last.end].width() as u64),
        "cursor column: {json}"
    );
}

fn eval_json(host: &UiLuaHost, lua: &str) -> serde_json::Value {
    let value = host.lua.load(lua).eval::<Value>().expect("lua eval");
    lua_value_to_json_serde(value).expect("json conversion")
}

#[test]
fn input_layout_returns_the_rows_in_view_and_the_cursor() {
    let host = make_host();

    // Offset 8 is the start of "three": the third of five rows, shown in the
    // middle of a three-row window.
    let view = eval_json(
        &host,
        r#"return rb.ui.input.layout("one\ntwo\nthree\nfour\nfive", 8, 40, 3)"#,
    );

    assert_eq!(view["rows"], serde_json::json!(["two", "three", "four"]));
    assert_eq!(view["first"], 2, "1-based index of the first row in view");
    assert_eq!(view["total"], 5);
    assert_eq!(view["lines"], 5);
    assert_eq!(
        view["cursor"],
        serde_json::json!({
            "row": 3,
            "line": 3,
            "col": 0,
            "before": "",
            "at": "t",
            "after": "hree",
        })
    );
}

#[test]
fn input_layout_wraps_and_counts_rows_apart_from_lines() {
    let host = make_host();

    let view = eval_json(
        &host,
        r#"return rb.ui.input.layout("hello world foo bar", 19, 12, 5)"#,
    );

    assert_eq!(view["rows"], serde_json::json!(["hello world", "foo bar"]));
    assert_eq!((&view["total"], &view["lines"]), (&2.into(), &1.into()));
    assert_eq!(view["cursor"]["row"], 2);
    assert_eq!(view["cursor"]["col"], 7);
    assert_eq!(view["cursor"]["at"], " ", "past the text: an empty cell");
}

#[test]
fn input_layout_defaults_the_cursor_to_the_end_and_clamps_arguments() {
    let host = make_host();

    let view = eval_json(&host, r#"return rb.ui.input.layout("abc", nil, 40, 3)"#);
    assert_eq!(view["cursor"]["col"], 3);

    // A negative cursor and zero sizes are clamped, not an error: a width or
    // height of zero can come out of a panel squeezed to nothing.
    let view = eval_json(&host, r#"return rb.ui.input.layout("abc", -5, 0, 0)"#);
    assert_eq!(view["rows"], serde_json::json!(["a"]));
    assert_eq!(view["total"], 3);
    assert_eq!(view["cursor"]["row"], 1);
    assert_eq!(view["cursor"]["col"], 0);

    // A cursor past the end lands on the end.
    let view = eval_json(&host, r#"return rb.ui.input.layout("abc", 99, 40, 3)"#);
    assert_eq!(view["cursor"]["col"], 3);
}

#[test]
fn input_layout_expands_tabs_and_measures_wide_characters() {
    let host = make_host();

    let view = eval_json(&host, r#"return rb.ui.input.layout("a\tb", 3, 40, 3)"#);
    assert_eq!(view["rows"], serde_json::json!(["a   b"]));
    assert_eq!(view["cursor"]["col"], 5);

    // The cursor on a multi-byte character gets the whole character.
    let view = eval_json(&host, r#"return rb.ui.input.layout("日本語", 3, 40, 3)"#);
    assert_eq!(view["cursor"]["before"], "日");
    assert_eq!(view["cursor"]["at"], "本");
    assert_eq!(view["cursor"]["after"], "語");
    assert_eq!(view["cursor"]["col"], 2);
}

// Moving the cursor onto a multi-byte character used to slice one byte out
// of it for the cursor span. Both halves were invalid UTF-8, were dropped on
// the way to the renderer, and the rest of the row disappeared.
#[test]
fn input_panel_keeps_the_row_when_the_cursor_is_on_a_multibyte_character() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 7 },
                "mode": "insert",
                "input": { "text": "héllo wörld", "cursor": 1 },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    assert!(text.contains("❯ héllo wörld"), "row lost its text: {text}");
    let RenderNode::Card(card) = &node else {
        panic!("expected card node");
    };
    let on_cursor = card.children.iter().any(|child| {
        matches!(child, RenderNode::Line(l) if l.spans.iter().any(|s| {
            s.style.as_deref() == Some("ui.input.cursor") && s.text == "é"
        }))
    });
    assert!(on_cursor, "the cursor cell must hold the whole character");
}

#[test]
fn input_panel_shows_tabs_as_spaces() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let text = "if x:\n\treturn 1";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 7, "x": 0, "y": 0 },
                "mode": "insert",
                "input": { "text": text, "cursor": text.len() },
                "state": {},
            }),
        )
        .expect("input render ok");

    let rendered = collect_text(&node);
    assert!(
        rendered.contains("      return 1"),
        "tab should indent by four cells after the gutter: {rendered:?}"
    );
    assert!(
        !rendered.contains('\t'),
        "no raw tab may reach the terminal"
    );
    // Border, prompt gutter, four cells of tab, eight of "return 1".
    assert_eq!(published_input_state(&host)["cursor_x"], 15);
}

// The default render deadline is the point of this test, so no untimed host.
// Wrapping this buffer in Lua took several seconds; the deadline cut the
// render off and the input panel was replaced by an error.
#[test]
fn input_panel_renders_a_multi_megabyte_buffer_inside_the_render_deadline() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let text =
        "the quick brown fox jumps over the lazy dog 0123456789 abcdefghij\n".repeat(100_000);
    assert!(text.len() > 6_000_000);
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 120, "height": 7, "x": 0, "y": 0 },
                "mode": "insert",
                "input": { "text": text, "cursor": text.len() },
                "state": {},
            }),
        )
        .expect("a large paste must render inside the panel deadline");

    let RenderNode::Card(card) = &node else {
        panic!("expected card node");
    };
    assert_eq!(card.children.len(), 5, "only the rows in view are drawn");
    assert_eq!(
        card.title.as_deref(),
        Some(" row 100001/100001 "),
        "the title says where the cursor is among the hidden rows"
    );
}

#[test]
fn input_panel_overflow_warning_survives_hidden_hints_and_missing_edges() {
    for (border, top, bottom, pad_top, pad_bottom) in [
        ("none", "", "", 0u16, 0u16),
        ("custom", "", "▀", 0, 0),
        ("custom", "", "", 0, 0),
        ("custom", "▀", "", 0, 0),
        ("none", "", "", 1, 0),
        ("none", "", "", 0, 1),
    ] {
        let host = make_host();
        host.load_stdlib().unwrap();
        // The placeholder of an empty input is not the subject here.
        host.lua
            .load(format!(
                r#"rb.opt.ui.input = {{ border = {border:?}, footer_hints = false,
                    frame = {{ top = {top:?}, bottom = {bottom:?} }},
                    padding = {{ top = {pad_top}, bottom = {pad_bottom} }},
                    placeholder = "" }}"#
            ))
            .exec()
            .unwrap();
        for (width, height) in [(40, 4), (1, 4), (40, 1), (0, 0)] {
            for overflow in [false, true] {
                let text = if overflow {
                    "界e\u{301}\n".repeat(20)
                } else {
                    "".into()
                };
                let node = host.call_panel_render(&input_renderer_id(&host), serde_json::json!({
                    "panel_id": "input", "area": {"width": width, "height": height},
                    "mode": "insert", "input": {"text": text, "cursor": text.len()}, "state": {}
                })).unwrap();
                let rendered = collect_text(&node);
                assert!(!rendered.contains("enter sends"));
                let RenderNode::Card(card) = &node else {
                    panic!("expected card")
                };
                assert!(card.children.len() <= height as usize);
                let state = published_input_state(&host);
                if overflow && height > 0 {
                    assert!(
                        rendered.contains(if width >= 40 { "row 21/21" } else { "…" }),
                        "{border} {top:?} {bottom:?} {width}x{height}: {rendered:?}"
                    );
                }
                if height <= 1 && overflow {
                    assert!(state.get("cursor_y").is_none());
                }
                if !overflow && height == 4 {
                    assert!(!rendered.contains("row ") && !rendered.contains('…'));
                    assert_eq!(
                        state["cursor_y"],
                        u64::from(pad_top) + u64::from(!top.is_empty())
                    );
                }
                if overflow && width == 40 && height == 4 {
                    let y = state["cursor_y"].as_u64().unwrap() as usize;
                    let RenderNode::Line(line) = &card.children[y] else {
                        panic!("expected line")
                    };
                    assert!(
                        line.spans
                            .iter()
                            .any(|s| s.style.as_deref() == Some("ui.input.cursor"))
                    );
                }
            }
        }
    }
}

#[test]
fn input_panel_has_no_row_title_when_everything_is_in_view() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 7 },
                "mode": "insert",
                "input": { "text": "one\ntwo", "cursor": 0 },
                "state": {},
            }),
        )
        .expect("input render ok");

    let RenderNode::Card(card) = &node else {
        panic!("expected card node");
    };
    assert_eq!(card.title, None);
}

#[test]
fn input_panel_sentence_repro_contains_target_rows() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let text = "asdasdfasdfasdfas hoi we asd doing today. more typing and more testing of wrapping here. hopefully we get this working here soon. right on mates. my fingers are crossed that this works. nope still not working and jumping from the g in that jumping to the period after mates when i do an up arrow.";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 80, "height": 24, "x": 0, "y": 0 },
                "mode": "insert",
                "input": {
                    "text": text,
                    "cursor": text.rfind('.').unwrap(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let rendered = collect_text(&node);
    assert!(
        rendered.contains("jumping to the period"),
        "expected target row text: {rendered}"
    );
    assert!(
        rendered.contains("when i do an up arrow."),
        "expected cursor row text: {rendered}"
    );
}

#[test]
fn input_panel_wraps_preserves_cursor_styling() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // Place the cursor in the middle of the wrapped text (byte 10 = 'k').
    let long_text = "abcdefghijklmnopqrstuvwxyz";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 20, "height": 7 },
                "mode": "insert",
                "input": {
                    "text": long_text,
                    "cursor": 10,
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    // The cursor should be on the first visual line, which contains the
    // prompt prefix and the first wrapped portion of text.
    let text = collect_text(&node);
    assert!(
        text.contains("❯ abcdefghijklmno"),
        "first wrapped segment should be visible: {text}"
    );
    assert!(
        text.contains("  pqrstuvwxyz"),
        "second wrapped segment should be visible: {text}"
    );

    // Verify the cursor character 'k' is styled (appears in a separate
    // span). Collect text merges spans; just check the cursor line exists.
    let card = match &node {
        RenderNode::Card(c) => c,
        _ => panic!("expected card node"),
    };
    let cursor_line = card
        .children
        .iter()
        .find_map(|child| match child {
            RenderNode::Line(l) => {
                let joined: String = l.spans.iter().map(|s| s.text.as_str()).collect();
                if joined.contains("k") {
                    return Some(l);
                }
                None
            }
            _ => None,
        })
        .expect("should find a line containing 'k'");
    // The cursor line should have at least 3 spans (prefix, before, cursor,
    // after) — the cursor character is isolated in its own span.
    assert!(
        cursor_line.spans.len() >= 3,
        "cursor line should have cursor in its own span, got {} spans",
        cursor_line.spans.len()
    );
}

#[test]
fn input_panel_no_wrap_when_text_fits() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let short_text = "hello";
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 40, "height": 7 },
                "mode": "insert",
                "input": {
                    "text": short_text,
                    "cursor": short_text.len(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    // Short text should appear on a single line with no wrapping.
    assert!(
        text.contains("❯ hello"),
        "short text should appear unsplit: {text}"
    );
    assert!(
        !text.contains("  hello"),
        "short text should not produce a continuation line: {text}"
    );
}

#[test]
fn write_file_card_shows_path_header_and_content_preview() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "write_file",
                "input": {
                    "path": "recipe.txt",
                    "content": "Cinnamon Bagels\n\nIngredients:\n- flour"
                }
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("recipe.txt"),
        "header must show the path: {text}"
    );
    assert!(
        !text.contains("content:") && !text.contains("Bagels\\"),
        "header must not dump the raw args table: {text}"
    );
    assert!(
        text.contains("+ Cinnamon Bagels"),
        "content preview lines missing: {text}"
    );
    assert!(
        text.contains("+ - flour"),
        "content preview should include later lines: {text}"
    );
}

#[test]
fn write_file_card_caps_long_content_preview() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let content = (1..=40)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "write_file",
                "input": { "path": "big.txt", "content": content }
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("+ line 12"),
        "preview should show the capped head: {text}"
    );
    assert!(
        !text.contains("+ line 13"),
        "preview must stop at the cap: {text}"
    );
    assert!(
        text.contains("28 more lines"),
        "hidden-line count missing: {text}"
    );
}

#[test]
fn input_panel_cursor_at_wrap_boundary_on_second_segment() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // "abcdefghijklmnop" is 16 chars. With width 20 → content_width = 16.
    // The text exactly fills one line. Cursor at byte 10 ('k') is on the
    // first (and only) visual segment. Now use a narrower width to force
    // two segments and place the cursor at the start of the second one.
    let long_text = "abcdefghijklmnopqrstuvwxyz";
    // width=14 → content_width = 14-2-1-1 = 10 chars per line
    // Segments: "abcdefghij" (10), "klmnopqrst" (10), "uvwxyz" (6)
    // Cursor at byte 10 → character 'k' → start of second segment.
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 14, "height": 10 },
                "mode": "insert",
                "input": {
                    "text": long_text,
                    "cursor": 10,
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    // The cursor line should contain 'k' styled as the cursor character.
    let card = match &node {
        RenderNode::Card(c) => c,
        _ => panic!("expected card node"),
    };
    // Find the line containing 'k' as a cursor-styled span.
    let found = card.children.iter().any(|child| {
        if let RenderNode::Line(l) = child {
            l.spans
                .iter()
                .any(|s| s.style.as_deref() == Some("ui.input.cursor") && s.text == "k")
        } else {
            false
        }
    });
    assert!(found, "cursor should be on 'k' (start of second segment)");
}

#[test]
fn input_panel_wrapped_viewport_scrolls_to_keep_cursor_visible() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // Build text that wraps into many visual lines in a small viewport.
    // Width=10 → content_width = 6. "abcdefghijklmno" → "abcdef","ghijkl","mno" = 3 visual lines.
    let long_text = "abcdefghijklmno";
    // Viewport height=3 → inner=1, only 1 line visible.
    // Cursor at the end (byte 15, on the last segment "mno") → should scroll
    // so that segment is visible.
    let node = host
        .call_panel_render(
            &input_renderer_id(&host),
            serde_json::json!({
                "panel_id": "input",
                "area": { "width": 10, "height": 5 },
                "mode": "insert",
                "input": {
                    "text": long_text,
                    "cursor": long_text.len(),
                },
                "state": {},
            }),
        )
        .expect("input render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("mno"),
        "last wrapped segment should be visible via scroll: {text}"
    );
}

#[test]
fn lua_viewport_variable_height_helper_returns_expected_window() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let value = host
        .lua
        .load(
            r#"
                return rb.ui.viewport.variable_height({ 3, 5, 4, 6 }, 5, 4)
            "#,
        )
        .eval::<Value>()
        .expect("viewport helper eval");
    let json = lua_value_to_json_serde(value).expect("json conversion");

    assert_eq!(json["clamped_offset"], 4);
    assert_eq!(json["first_visible"], 2);
    assert_eq!(json["last_visible"], 3);
    assert_eq!(json["trailing_rows"], 0);
}

#[test]
fn lua_viewport_compensate_growth_helper() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // Scrolled up (offset 10) with 5 rows appended at the bottom: the offset
    // grows by the same 5 rows so the reading position holds.
    let scrolled = host
        .lua
        .load(r#"return rb.ui.viewport.compensate_growth(10, 100, 105)"#)
        .eval::<u32>()
        .expect("compensate_growth eval");
    assert_eq!(scrolled, 15);

    // Pinned to the tail (offset 0): stays pinned, keeps following new output.
    let pinned = host
        .lua
        .load(r#"return rb.ui.viewport.compensate_growth(0, 100, 130)"#)
        .eval::<u32>()
        .expect("compensate_growth eval");
    assert_eq!(pinned, 0);
}

#[test]
fn lua_viewport_helpers_take_rows_past_65535() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let value = host
        .lua
        .load(r#"return rb.ui.viewport.fixed_height(100000, 1, 40, 70000)"#)
        .eval::<Value>()
        .expect("fixed_height eval");
    let json = lua_value_to_json_serde(value).expect("json conversion");
    assert_eq!(json["clamped_offset"], 70_000);
    assert_eq!(json["first_visible"], 29_960);
    assert_eq!(json["trailing_rows"], 70_000);

    let value = host
        .lua
        .load(
            r#"
                local heights = {}
                for i = 1, 50000 do heights[i] = 2 end
                return rb.ui.viewport.variable_height(heights, 40, 70000)
            "#,
        )
        .eval::<Value>()
        .expect("variable_height eval");
    let json = lua_value_to_json_serde(value).expect("json conversion");
    assert_eq!(json["leading_rows"], 29_960);

    let grown = host
        .lua
        .load(r#"return rb.ui.viewport.compensate_growth(70000, 100000, 100500)"#)
        .eval::<u32>()
        .expect("compensate_growth eval");
    assert_eq!(grown, 70_500);
}

#[test]
fn transcript_panel_publishes_item_map_for_navigation() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // A user message, an assistant read_file call + result, and a
    // thinking block — one navigable item each.
    host.call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "transcript_cursor": "call-1",
                "folds": {},
                "state": {
                    "transcript": {
                        "messages": [
                            { "id": "u1", "role": "User", "content": [{ "type": "text", "text": "read it" }], "created_at": 1 },
                            { "id": "a1", "role": "Assistant", "content": [
                                { "type": "thinking", "text": "Let me look.\nsecond line." },
                                { "type": "tool_use", "id": "call-1", "name": "read_file", "input": { "path": "x.rs" } }
                            ], "created_at": 2 },
                            { "id": "r1", "role": "User", "content": [
                                { "type": "tool_result", "tool_use_id": "call-1", "output": "line1\nline2\nline3\nline4\nline5\nline6\nline7" }
                            ], "created_at": 3 }
                        ],
                        "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                    }
                }
            }),
        )
        .expect("panel render ok");

    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    let json = lua_value_to_json_serde(panel_state).expect("json conversion");

    let item_map = json["item_map"].as_array().expect("item_map is an array");
    assert!(
        json["viewport_height"].as_u64().unwrap_or(0) > 0,
        "viewport_height should be published: {json}"
    );

    // Find the read_file card item.
    let call = item_map
        .iter()
        .find(|e| e["item_id"] == "call-1")
        .expect("read_file item present");
    assert_eq!(call["foldable"], true);
    assert_eq!(call["fold_id"], "call-1");
    assert_eq!(call["fold_type"], "read_file");
    assert_eq!(call["open"], false, "read_file collapses by default");
    assert!(call["start_row"].as_u64().is_some());
    assert!(
        call["end_row"].as_u64().unwrap() > call["start_row"].as_u64().unwrap(),
        "end_row must be past start_row"
    );

    // Thinking item keyed message:block_index (block 1 of message a1).
    let thinking = item_map
        .iter()
        .find(|e| e["item_id"] == "a1:1")
        .expect("thinking item present");
    assert_eq!(thinking["foldable"], true);
    assert_eq!(thinking["fold_type"], "thinking");
    assert_eq!(thinking["open"], false);

    // The plain user message is a non-foldable navigable item.
    let user = item_map
        .iter()
        .find(|e| e["item_id"] == "u1")
        .expect("user message item present");
    assert_eq!(user["foldable"], false);
    assert!(user.get("fold_id").is_none() || user["fold_id"].is_null());

    // Items are ordered top-to-bottom by start_row with no gaps in ranges.
    let mut last = 0u64;
    for entry in item_map {
        let s = entry["start_row"].as_u64().unwrap();
        assert!(s >= last, "item_map must be in visual order: {json}");
        last = s;
    }
}

#[test]
fn transcript_panel_virtualizes_large_history() {
    // Untimed: a 400-message ctx can trip the 8ms render deadline during ctx
    // marshalling under parallel test load — a timing artifact unrelated to what
    // this test asserts (viewport virtualization).
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");

    let messages: Vec<serde_json::Value> = (0..400)
        .map(|idx| {
            serde_json::json!({
                "id": format!("m{idx}"),
                "role": "Assistant",
                "content": [
                    { "type": "text", "text": format!("message {idx} {}", "x".repeat(120)) }
                ],
                "created_at": idx,
            })
        })
        .collect();

    let node = render_until_complete(&host, || {
        host.call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 12 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": {
                    "transcript": {
                        "messages": messages,
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false
                        }
                    }
                }
            }),
        )
        .expect("panel render ok")
    });

    let text = collect_text(&node);
    assert!(
        !text.contains("message 0 "),
        "oldest message should be virtualized out: {text}"
    );
    assert!(
        text.contains("message 399"),
        "latest message should stay visible: {text}"
    );
}

// ── Oversized user messages and queued cards ────────────────────────────────

fn user_message(id: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "role": "User",
        "content": [{ "type": "text", "text": text }],
        "created_at": 0,
    })
}

// The default render deadline is the point of this test. A pasted log of this
// size took over a second to wrap, on every frame, so the transcript panel
// was cut off by the deadline and replaced by an error.
#[test]
fn transcript_shows_the_head_of_an_oversized_user_message() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let text = (1..=20_000)
        .map(|i| format!("pasted log line {i} with some more text to make it realistic"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.len() > 1_000_000);

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            base_ctx(&[user_message("u0", &text)]),
        )
        .expect("an oversized message must render inside the panel deadline");

    let rendered = collect_text(&node);
    assert!(
        rendered.contains("pasted log line 1000 "),
        "the last line kept is in view at the bottom: {rendered}"
    );
    assert!(
        !rendered.contains("pasted log line 1001 "),
        "lines past the limit are not drawn: {rendered}"
    );
    assert!(
        rendered.contains("… 19000 more lines (1.1 MB) not shown"),
        "the band must say how much it left out: {rendered}"
    );
    let total_rows = published_panel(&host)["total_rows"].as_u64().unwrap();
    assert!(
        total_rows < 1_100,
        "the transcript must hold about a thousand rows, not {total_rows}"
    );
}

#[test]
fn transcript_draws_a_user_message_within_the_limits_in_full() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");

    let text = (1..=1_000)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            base_ctx(&[user_message("u0", &text)]),
        )
        .expect("panel render ok");

    let rendered = collect_text(&node);
    assert!(
        rendered.contains("line 1000"),
        "last line drawn: {rendered}"
    );
    assert!(
        !rendered.contains("not shown"),
        "nothing was cut, so nothing may be claimed: {rendered}"
    );

    // One line more, and exactly that line is left out. (A new id: rendered
    // rows are cached per message.)
    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            base_ctx(&[user_message("u1", &format!("{text}\nline 1001"))]),
        )
        .expect("panel render ok");
    let rendered = collect_text(&node);
    assert!(
        rendered.contains("… 1 more line (") && !rendered.contains("line 1001"),
        "{rendered}"
    );
}

// A message that is one enormous line has no line break to cut at. The cut
// must fall between two characters: half a character is invalid UTF-8, and a
// span that is not valid UTF-8 is dropped on the way to the renderer.
#[test]
fn transcript_cuts_one_enormous_line_between_characters() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    // 150 KB of a three-byte character; the 64 KiB limit falls inside one.
    let text = "日".repeat(50_000);
    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            base_ctx(&[user_message("u0", &text)]),
        )
        .expect("panel render ok");

    let rendered = collect_text(&node);
    assert!(
        rendered.contains("… 82.5 KB more not shown"),
        "65535 of 150000 bytes are shown: {rendered}"
    );
    let band: Vec<&str> = rendered
        .lines()
        .filter(|line| line.contains('日'))
        .collect();
    assert!(
        !band.is_empty(),
        "the head of the line is drawn: {rendered}"
    );
    assert!(
        band.iter().all(|line| !line.contains('\u{fffd}')),
        "no row may hold half a character"
    );
}

#[test]
fn transcript_queued_card_shows_the_preview_and_what_it_leaves_out() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");

    let mut ctx = base_ctx(&[]);
    ctx["state"]["transcript"]["queued_messages"] = serde_json::json!([
        { "text": "first line\n\tindented line", "index": 0, "hidden_lines": 37 },
    ]);
    let node = host
        .call_panel_render(&transcript_renderer_id(&host), ctx)
        .expect("panel render ok");

    let rendered = collect_text(&node);
    assert!(rendered.contains("queued"), "{rendered}");
    assert!(rendered.contains("  first line"), "{rendered}");
    assert!(
        rendered.contains("      indented line"),
        "the tab is drawn as spaces: {rendered:?}"
    );
    assert!(
        !rendered.contains('\t'),
        "no raw tab may reach the terminal"
    );
    assert!(rendered.contains("… 37 more lines"), "{rendered}");
}

#[test]
fn transcript_queued_card_without_hidden_lines_has_no_note() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");

    let mut ctx = base_ctx(&[]);
    ctx["state"]["transcript"]["queued_messages"] =
        serde_json::json!([{ "text": "only line", "index": 0, "hidden_lines": 0 }]);
    let node = host
        .call_panel_render(&transcript_renderer_id(&host), ctx)
        .expect("panel render ok");

    let rendered = collect_text(&node);
    assert!(rendered.contains("  only line"), "{rendered}");
    assert!(!rendered.contains("more line"), "{rendered}");
}

// ── Cross-frame flattened-row cache (#68) ───────────────────────────────────
//
// The panel caches the flattened committed-history prefix (rows + item_map)
// across frames so an unchanged history costs O(viewport), not O(transcript).
// These cases pin the correctness of the fast path against a cold rebuild, the
// invalidation on history change, and the per-frame timing win.

// A multi-turn conversation: each turn is a user prompt, an assistant
// thinking+read_file turn, and the tool result. Exercises every item kind
// (plain user run, foldable thinking card, foldable read_file card) and
// cross-message call/result correlation.
fn conversation(turns: usize) -> Vec<serde_json::Value> {
    let mut msgs = Vec::new();
    for t in 0..turns {
        msgs.push(serde_json::json!({
            "id": format!("u{t}"),
            "role": "User",
            "content": [{ "type": "text", "text": format!("please read file {t} {}", "y".repeat(48)) }],
            "created_at": (t * 3) as i64,
        }));
        msgs.push(serde_json::json!({
            "id": format!("a{t}"),
            "role": "Assistant",
            "content": [
                { "type": "thinking", "text": format!("thinking about {t}\nsecond thought line") },
                { "type": "tool_use", "id": format!("call{t}"), "name": "read_file", "input": { "path": format!("f{t}.rs") } }
            ],
            "created_at": (t * 3 + 1) as i64,
        }));
        msgs.push(serde_json::json!({
            "id": format!("r{t}"),
            "role": "User",
            "content": [
                { "type": "tool_result", "tool_use_id": format!("call{t}"), "output": format!("out {t} line one\nout {t} line two") }
            ],
            "created_at": (t * 3 + 2) as i64,
        }));
    }
    msgs
}

fn base_ctx(messages: &[serde_json::Value]) -> serde_json::Value {
    serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 80, "height": 20 },
        "scroll_offset": 0,
        "mode": "normal",
        "folds": {},
        "state": {
            "transcript": {
                "messages": messages,
                "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
            }
        }
    })
}

fn published_panel(host: &UiLuaHost) -> serde_json::Value {
    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    lua_value_to_json_serde(panel_state).expect("json conversion")
}

fn published_item_map(host: &UiLuaHost) -> serde_json::Value {
    published_panel(host)["item_map"].clone()
}

// Cold histories build cooperatively. Stop on the completing frame so its
// newly published item_map is not replaced by a subsequent cache-hit frame.
fn render_until_complete<T>(host: &UiLuaHost, mut render: impl FnMut() -> T) -> T {
    host.registries.effects.drain();
    for _ in 0..1_000 {
        let node = render();
        let effects = host.registries.effects.drain();
        if published_panel(host)["loading"] != serde_json::json!(true) {
            return node;
        }
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, api::UiEffect::RequestRedraw)),
            "loading transcript must request another frame"
        );
    }
    panic!("transcript did not finish building within 1,000 frames");
}

fn completed_transcript_render(
    host: &UiLuaHost,
    renderer: &str,
    ctx: serde_json::Value,
) -> RenderNode {
    render_until_complete(host, || {
        host.call_panel_render(renderer, ctx.clone())
            .expect("panel render ok")
    })
}

// (1) Re-rendering an unchanged large history hits the cross-frame cache and
// must produce byte-identical output — render tree and item_map — to a cold
// render of the same state on a fresh host.
#[test]
fn transcript_panel_warm_render_matches_cold() {
    let messages = conversation(30);

    // Warm host: render twice. The second render hits the frame cache.
    let warm_host = make_host_untimed();
    warm_host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&warm_host);
    let cold_on_warm_host = completed_transcript_render(&warm_host, &renderer, base_ctx(&messages));
    // The first render is a cache miss: it publishes the full item_map.
    let first_panel = published_panel(&warm_host);
    let warm_node = warm_host
        .call_panel_render(&renderer, base_ctx(&messages))
        .expect("second render ok");
    // The second render is a cache hit: it omits the item_map and flags it
    // unchanged so the runtime carries the previous one forward.
    let warm_panel = published_panel(&warm_host);

    // Fresh host: a guaranteed-cold render of the same state.
    let cold_host = make_host_untimed();
    cold_host.load_stdlib().expect("load stdlib ok");
    let cold_node = completed_transcript_render(
        &cold_host,
        &transcript_renderer_id(&cold_host),
        base_ctx(&messages),
    );
    let cold_map = published_item_map(&cold_host);

    // The visible render tree is always fully published, so warm == cold there.
    assert_eq!(
        collect_text(&warm_node),
        collect_text(&cold_node),
        "warm (cached) render tree must match a cold render"
    );
    assert_eq!(
        collect_text(&cold_on_warm_host),
        collect_text(&cold_node),
        "first render on the warm host must also match the cold render"
    );

    // The miss frame publishes an item_map identical to a cold render's.
    assert_eq!(
        first_panel["item_map"], cold_map,
        "first (miss) item_map must match a cold render"
    );
    assert!(
        cold_map.as_array().map(|a| a.len()).unwrap_or(0) >= 30 * 3,
        "large history should publish an item per navigable element: {cold_map}"
    );

    // The hit frame skips the item_map to avoid re-serializing it every frame.
    assert_eq!(
        warm_panel["item_map_unchanged"],
        serde_json::json!(true),
        "cache-hit frame must flag the item_map unchanged: {warm_panel}"
    );
    assert!(
        warm_panel
            .get("item_map")
            .map(|v| v.is_null())
            .unwrap_or(true),
        "cache-hit frame must omit the item_map payload: {warm_panel}"
    );
    // The per-frame viewport fields are still published on the hit frame.
    assert!(
        warm_panel["total_rows"].as_u64().unwrap_or(0) > 0,
        "cache-hit frame must still publish viewport fields: {warm_panel}"
    );
}

// Issue #72: while the user has scrolled up, streaming output appended at the
// bottom must not slide the transcript under them. The rows above the visible
// window (`leading_rows` == the content's top-of-window row for a
// unit-height item grid) must hold constant as `total_rows` grows.
#[test]
fn transcript_holds_reading_position_while_streaming_when_scrolled_up() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);
    let messages = conversation(30);

    // Frame 1: scrolled up 10 rows, nothing streaming yet. A fresh host has no
    // prior total, so no compensation runs — the offset clamps to 10.
    let mut ctx1 = base_ctx(&messages);
    ctx1["scroll_offset"] = serde_json::json!(10);
    completed_transcript_render(&host, &renderer, ctx1);
    let p1 = published_panel(&host);
    let total1 = p1["total_rows"].as_u64().expect("total_rows 1");
    let lead1 = p1["leading_rows"].as_u64().expect("leading_rows 1");
    let off1 = p1["scroll"]["offset"].as_u64().expect("offset 1");
    assert_eq!(off1, 10, "offset clamps to 10 on the first frame: {p1}");

    // Frame 2: streaming appends rows at the bottom. Feed back the offset the
    // panel published last frame (as the runtime does), so only this frame's
    // growth is folded in.
    let mut ctx2 = base_ctx(&messages);
    ctx2["scroll_offset"] = serde_json::json!(off1);
    ctx2["state"]["transcript"]["streaming"]["text"] =
        serde_json::json!("streamed line 1\nstreamed line 2\nstreamed line 3\nstreamed line 4");
    host.call_panel_render(&renderer, ctx2)
        .expect("frame 2 render");
    let p2 = published_panel(&host);
    let total2 = p2["total_rows"].as_u64().expect("total_rows 2");
    let lead2 = p2["leading_rows"].as_u64().expect("leading_rows 2");
    let off2 = p2["scroll"]["offset"].as_u64().expect("offset 2");

    assert!(
        total2 > total1,
        "streaming must grow the content: {total1} -> {total2}"
    );
    assert_eq!(
        lead2, lead1,
        "reading position (rows above the window) must hold steady while streaming"
    );
    assert_eq!(
        off2,
        off1 + (total2 - total1),
        "offset must absorb the bottom growth exactly"
    );
}

// The complement of the case above: at offset 0 the viewport is pinned to the
// live tail and must keep following new output as it streams in.
#[test]
fn transcript_stays_pinned_to_tail_while_streaming_at_bottom() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);
    let messages = conversation(30);

    completed_transcript_render(&host, &renderer, base_ctx(&messages));
    let vh = published_panel(&host)["viewport_height"]
        .as_u64()
        .expect("viewport_height");

    let mut ctx2 = base_ctx(&messages);
    ctx2["state"]["transcript"]["streaming"]["text"] =
        serde_json::json!("streamed line 1\nstreamed line 2\nstreamed line 3");
    host.call_panel_render(&renderer, ctx2)
        .expect("frame 2 render");
    let p2 = published_panel(&host);
    let total2 = p2["total_rows"].as_u64().expect("total_rows 2");
    let lead2 = p2["leading_rows"].as_u64().expect("leading_rows 2");
    let off2 = p2["scroll"]["offset"].as_u64().expect("offset 2");

    assert_eq!(off2, 0, "offset stays pinned to the live tail: {p2}");
    assert_eq!(
        lead2,
        total2 - vh,
        "the window keeps following the newest rows: {p2}"
    );
}

// (2) Appending a message invalidates the cache: the new message is rendered
// and the item_map is extended, matching a cold render of the grown history.
#[test]
fn transcript_panel_append_invalidates_cache() {
    let mut messages = conversation(30);

    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);
    // Warm the cache on the pre-append history.
    completed_transcript_render(&host, &renderer, base_ctx(&messages));
    let before_len = published_item_map(&host)
        .as_array()
        .map(|a| a.len())
        .unwrap_or(0);

    // Append a fresh assistant message and re-render.
    messages.push(serde_json::json!({
        "id": "a-new",
        "role": "Assistant",
        "content": [{ "type": "text", "text": "APPENDED_MARKER final answer" }],
        "created_at": 10_000,
    }));
    let node = completed_transcript_render(&host, &renderer, base_ctx(&messages));
    let after_map = published_item_map(&host);

    assert!(
        collect_text(&node).contains("APPENDED_MARKER"),
        "appended message must be rendered after a cached frame"
    );
    assert_eq!(
        after_map.as_array().map(|a| a.len()).unwrap_or(0),
        before_len + 1,
        "item_map should gain exactly the appended message's item"
    );

    // The post-append state must equal a cold render of the same history.
    let cold_host = make_host_untimed();
    cold_host.load_stdlib().expect("load stdlib ok");
    let cold_node = completed_transcript_render(
        &cold_host,
        &transcript_renderer_id(&cold_host),
        base_ctx(&messages),
    );
    assert_eq!(
        collect_text(&node),
        collect_text(&cold_node),
        "post-append render must match a cold render"
    );
    assert_eq!(
        after_map,
        published_item_map(&cold_host),
        "post-append item_map must match a cold render"
    );
}

// (3) A tool_result arriving in a new message for an older call invalidates the
// cache and re-renders that earlier call's message with the result nested in.
#[test]
fn transcript_panel_late_result_updates_earlier_message() {
    // History whose last assistant call has no result yet. A custom tool is
    // nonfoldable, so this cache test can observe the result without opening it.
    let mut messages = conversation(20);
    messages.push(serde_json::json!({
        "id": "a-open",
        "role": "Assistant",
        "content": [
            { "type": "tool_use", "id": "open-call", "name": "late_result_test", "input": { "pattern": "todo" } }
        ],
        "created_at": 9_000,
    }));

    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);
    let before = completed_transcript_render(&host, &renderer, base_ctx(&messages));
    assert!(
        !collect_text(&before).contains("LATE_RESULT_MARKER"),
        "result text must be absent before the result arrives"
    );

    // The tool result lands as a later message referencing the earlier call.
    messages.push(serde_json::json!({
        "id": "r-open",
        "role": "User",
        "content": [
            { "type": "tool_result", "tool_use_id": "open-call", "output": "LATE_RESULT_MARKER hit" }
        ],
        "created_at": 9_001,
    }));
    let after = completed_transcript_render(&host, &renderer, base_ctx(&messages));
    assert!(
        collect_text(&after).contains("LATE_RESULT_MARKER"),
        "late result must render under its call after a cached frame"
    );

    // Must match a cold render of the resolved state.
    let cold_host = make_host_untimed();
    cold_host.load_stdlib().expect("load stdlib ok");
    let cold_node = completed_transcript_render(
        &cold_host,
        &transcript_renderer_id(&cold_host),
        base_ctx(&messages),
    );
    assert_eq!(
        collect_text(&after),
        collect_text(&cold_node),
        "resolved render must match a cold render"
    );
}

// (4) Fold toggles, cursor moves, and search queries all still render correctly
// after the history has been cached by earlier frames — each visible render
// matches a cold render of the same interaction state.
#[test]
fn transcript_panel_interactions_correct_after_cached_frames() {
    let messages = conversation(30);

    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);
    // Warm the cache with two plain frames.
    completed_transcript_render(&host, &renderer, base_ctx(&messages));
    host.call_panel_render(&renderer, base_ctx(&messages))
        .expect("warm 2 ok");

    // Each interaction ctx, rendered warm (after the cached frames) and cold
    // (fresh host), must produce the same visible render tree. (The item_map is
    // content-derived and now carried forward across cache-hit interactions, so
    // it is not republished on cursor/search frames — its correctness is covered
    // by the dedicated no-invalidation tests below.)
    let interactions = [
        // Open a read_file card that is collapsed by default (content change).
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 80, "height": 20 },
            "scroll_offset": 0,
            "mode": "normal",
            "folds": { "call5": true },
            "state": { "transcript": { "messages": messages,
                "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
        }),
        // Move the nav cursor onto a specific card (decoration only).
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 80, "height": 20 },
            "scroll_offset": 0,
            "mode": "normal",
            "transcript_cursor": "call7",
            "folds": {},
            "state": { "transcript": { "messages": messages,
                "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
        }),
        // An active search query with matches highlighted (decoration only).
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 80, "height": 20 },
            "scroll_offset": 0,
            "mode": "normal",
            "folds": {},
            "search": { "query": "read file", "matches": [0, 3, 6], "current_message": 3 },
            "state": { "transcript": { "messages": messages,
                "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
        }),
    ];

    for (idx, ctx) in interactions.iter().enumerate() {
        let warm_node = completed_transcript_render(&host, &renderer, ctx.clone());

        let cold_host = make_host_untimed();
        cold_host.load_stdlib().expect("load stdlib ok");
        let cold_node = completed_transcript_render(
            &cold_host,
            &transcript_renderer_id(&cold_host),
            ctx.clone(),
        );

        assert_eq!(
            collect_text(&warm_node),
            collect_text(&cold_node),
            "interaction {idx}: warm render must match cold"
        );

        // Re-render the plain base ctx to restore the cached prefix for the
        // next interaction (mirrors real usage returning to the resting frame).
        completed_transcript_render(&host, &renderer, base_ctx(&messages));
    }
}

// A short history that fits entirely within the viewport, with two plain-text
// items whose text is easy to locate on a decorated line.
fn two_item_history() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({
            "id": "u1",
            "role": "User",
            "content": [{ "type": "text", "text": "USERONE prompt" }],
            "created_at": 1,
        }),
        serde_json::json!({
            "id": "a1",
            "role": "Assistant",
            "content": [{ "type": "text", "text": "ASSISTONE reply" }],
            "created_at": 2,
        }),
    ]
}

// The line carrying the cursor bar, if any. There must be at most one.
fn cursor_bar_line(node: &RenderNode) -> Option<String> {
    let bar = "\u{258c}"; // ▌
    let lines: Vec<String> = collect_text(node)
        .lines()
        .filter(|l| l.contains(bar))
        .map(|l| l.to_string())
        .collect();
    assert!(lines.len() <= 1, "at most one cursor-bar line: {lines:?}");
    lines.into_iter().next()
}

// (5) The decoration split: entering nav mode must NOT invalidate the content
// cache (the 85-90ms spike this fixes). The nav frame is a cache hit that
// carries the item_map forward, yet the cursor bar still appears on the focused
// item in the visible window.
#[test]
fn transcript_panel_nav_entry_does_not_invalidate_content_cache() {
    let messages = two_item_history();
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);

    let insert_ctx = serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 40, "height": 20 },
        "scroll_offset": 0,
        "mode": "insert",
        "folds": {},
        "state": { "transcript": { "messages": messages,
            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
    });
    // Insert mode: first render, a cache miss that publishes the item_map.
    let insert_node = host
        .call_panel_render(&renderer, insert_ctx)
        .expect("insert render ok");
    assert!(
        cursor_bar_line(&insert_node).is_none(),
        "insert mode shows no cursor bar"
    );
    let insert_panel = published_panel(&host);
    assert_eq!(
        insert_panel["item_map_unchanged"],
        serde_json::json!(false),
        "first render must publish the item_map: {insert_panel}"
    );

    // Enter nav mode with the cursor on the user item. Content is unchanged, so
    // this must be a cache hit (item_map_unchanged) — nav entry does not rebuild.
    let nav_ctx = serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 40, "height": 20 },
        "scroll_offset": 0,
        "mode": "normal",
        "transcript_cursor": "u1",
        "folds": {},
        "state": { "transcript": { "messages": messages,
            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
    });
    let nav_node = host
        .call_panel_render(&renderer, nav_ctx)
        .expect("nav render ok");
    let nav_panel = published_panel(&host);
    assert_eq!(
        nav_panel["item_map_unchanged"],
        serde_json::json!(true),
        "entering nav mode must be a content-cache hit, not a rebuild: {nav_panel}"
    );

    // The cursor bar decorates the focused (user) item's line.
    let bar_line = cursor_bar_line(&nav_node).expect("nav mode shows a cursor bar");
    assert!(
        bar_line.contains("USERONE"),
        "cursor bar must sit on the focused user item: {bar_line:?}"
    );
}

// (6) Moving the cursor between two nav frames must NOT invalidate the content
// cache, and the bar must move to the newly focused item.
#[test]
fn transcript_panel_cursor_move_does_not_invalidate_and_moves_bar() {
    let messages = two_item_history();
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);

    let nav_ctx = |cursor: &str| {
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 40, "height": 20 },
            "scroll_offset": 0,
            "mode": "normal",
            "transcript_cursor": cursor,
            "folds": {},
            "state": { "transcript": { "messages": messages,
                "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
        })
    };

    // Cursor on the user item (first render, a miss).
    let on_user = host
        .call_panel_render(&renderer, nav_ctx("u1"))
        .expect("cursor u1 render ok");
    let user_bar = cursor_bar_line(&on_user).expect("bar on u1");
    assert!(
        user_bar.contains("USERONE") && !user_bar.contains("ASSISTONE"),
        "bar starts on the user item: {user_bar:?}"
    );

    // Move the cursor to the assistant item. Content is unchanged → cache hit.
    let on_assistant = host
        .call_panel_render(&renderer, nav_ctx("a1"))
        .expect("cursor a1 render ok");
    let panel = published_panel(&host);
    assert_eq!(
        panel["item_map_unchanged"],
        serde_json::json!(true),
        "moving the cursor must not rebuild the content cache: {panel}"
    );
    let assistant_bar = cursor_bar_line(&on_assistant).expect("bar on a1");
    assert!(
        assistant_bar.contains("ASSISTONE") && !assistant_bar.contains("USERONE"),
        "bar moves to the assistant item: {assistant_bar:?}"
    );
}

// (5) Timing regression guard, in the spirit of the virtualization test: a warm
// (cache-hit) render of a large history is far cheaper than the cold render.
// Measured against the Lua render function directly, with the ctx marshalled
// once, so the comparison isolates the panel's per-frame cost from the fixed
// ctx-conversion cost that `call_panel_render` pays on every call.
#[test]
fn transcript_panel_warm_render_far_cheaper_than_cold() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");
    let messages = conversation(250); // 750 messages.
    let ctx = base_ctx(&messages);

    let renderer = transcript_renderer_id(&host);
    let key = host.get_callback_key(&renderer).expect("callback key");
    let func: mlua::Function = host.lua.registry_value(&key).expect("registry value");
    let ctx_val = json_to_lua_value(&host.lua, &ctx).expect("marshal ctx once");

    let render_once = || {
        let raw: Value = func.call(ctx_val.clone()).expect("render call ok");
        // Realize the node so lazy work (if any) is paid, matching call_panel_render.
        render_node_from_lua_value(raw).expect("node ok");
    };

    // Cold: include every cooperative slice needed to cache the full prefix.
    let t_cold = std::time::Instant::now();
    render_until_complete(&host, render_once);
    let cold = t_cold.elapsed();

    // Warm: history unchanged, so each render hits the frame cache. Take the
    // best of several to filter scheduler noise.
    let mut warm = std::time::Duration::from_secs(3600);
    for _ in 0..12 {
        let t = std::time::Instant::now();
        render_once();
        warm = warm.min(t.elapsed());
    }

    assert!(
        warm.saturating_mul(5) < cold,
        "warm render should be far cheaper than cold: cold={cold:?} warm={warm:?}"
    );
}

// ── Incremental streaming wrap cache (#68) ──────────────────────────────────
//
// append_streaming_rows re-wrapped the entire in-progress streaming text/thinking
// every frame — O(turn length), climbing as the turn grows. These pin the
// correctness of the incremental cache (identical to a cold full wrap), its
// reset at turn end, and the per-frame timing win.

fn streaming_ctx(text: &str, height: u64) -> serde_json::Value {
    serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 40, "height": height },
        "scroll_offset": 0,
        "mode": "insert",
        "state": { "transcript": { "messages": [],
            "streaming": { "text": text, "thinking": "", "tool_uses": [], "waiting": false } } }
    })
}

// (1) Growing streaming.text rendered incrementally (same host, cache reused and
// extended chunk by chunk) must produce byte-identical rows to a cold full wrap
// of the same text on a fresh host — at every step.
#[test]
fn transcript_streaming_incremental_wrap_matches_cold() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);

    // A mix of hard newlines (stable once passed) and a trailing partial line
    // (re-wrapped each frame), each long enough to word-wrap at width 40.
    let chunks = [
        "The quick brown fox jumps over the lazy dog again and again today.\n\n",
        "A second paragraph that also wraps across several lines when the width is small.\n",
        "Third and final partial line still being typed out right at this moment",
        " with more words appended after the fact to grow the open line further",
    ];

    let mut acc = String::new();
    for (step, chunk) in chunks.iter().enumerate() {
        acc.push_str(chunk);
        let warm = collect_text(
            &host
                .call_panel_render(&renderer, streaming_ctx(&acc, 400))
                .expect("warm streaming render ok"),
        );

        let cold_host = make_host_untimed();
        cold_host.load_stdlib().expect("load stdlib ok");
        let cold = collect_text(
            &cold_host
                .call_panel_render(
                    &transcript_renderer_id(&cold_host),
                    streaming_ctx(&acc, 400),
                )
                .expect("cold streaming render ok"),
        );

        assert_eq!(
            warm,
            cold,
            "step {step}: incremental streaming wrap must match a cold full wrap (len {})",
            acc.len()
        );
    }
}

// (2) Turn end resets the streaming wrap cache: the reply commits to history
// (rendered via the prefix cache), and the next turn's streaming text renders
// from scratch rather than reusing the previous turn's cached rows.
#[test]
fn transcript_streaming_cache_resets_on_turn_end() {
    let host = make_host_untimed();
    host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&host);

    // Turn 1: a multi-line streaming reply (so stable rows get cached).
    let turn1 = "First line of the reply here\nSecond line of the reply here\nThird line here\n";
    host.call_panel_render(&renderer, streaming_ctx(turn1, 400))
        .expect("turn 1 streaming render ok");

    // Turn end: streaming clears and the reply becomes a committed message.
    let committed = serde_json::json!({
        "panel_id": "transcript",
        "area": { "width": 40, "height": 400 },
        "scroll_offset": 0,
        "mode": "insert",
        "state": { "transcript": { "messages": [
            { "id": "a1", "role": "Assistant", "content": [{ "type": "text", "text": turn1 }], "created_at": 1 }
        ], "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false } } }
    });
    let after = collect_text(
        &host
            .call_panel_render(&renderer, committed)
            .expect("committed render ok"),
    );
    assert!(
        after.contains("First line of the reply"),
        "committed reply must render after turn end: {after}"
    );

    // Turn 2: a different multi-line streaming reply. If the cache had not reset
    // it would splice turn 1's stable rows; the render must match a cold host.
    let turn2 = "Totally different second turn\nWith its own distinct lines\nAnd a third\n";
    let warm2 = collect_text(
        &host
            .call_panel_render(&renderer, streaming_ctx(turn2, 400))
            .expect("turn 2 streaming render ok"),
    );
    let cold_host = make_host_untimed();
    cold_host.load_stdlib().expect("load stdlib ok");
    let cold2 = collect_text(
        &cold_host
            .call_panel_render(
                &transcript_renderer_id(&cold_host),
                streaming_ctx(turn2, 400),
            )
            .expect("cold turn 2 render ok"),
    );
    assert_eq!(
        warm2, cold2,
        "streaming cache must reset at turn end, not reuse turn 1 rows"
    );
}

// (3) Timing guard: after a large streaming.text has been built up incrementally,
// re-rendering it (re-wrapping only the trailing partial line) is far cheaper
// than a cold full wrap. Measured against the Lua render function directly with
// the ctx marshalled once, isolating render cost from ctx conversion.
#[test]
fn transcript_streaming_warm_render_far_cheaper_than_cold() {
    // ~2000 complete lines, each wrapping to a couple rows at width 40, plus a
    // short trailing partial line. Warm re-wraps only the partial; cold wraps all.
    let mut text = String::new();
    for i in 0..2000 {
        text.push_str(&format!(
            "line {i} with a fair number of words to force word wrapping here\n"
        ));
    }
    text.push_str("short tail");
    let ctx = streaming_ctx(&text, 24);

    // Warm host: render once to populate the streaming wrap cache to the last
    // newline, then time direct calls (each re-wraps only "short tail").
    let warm_host = make_host_untimed();
    warm_host.load_stdlib().expect("load stdlib ok");
    let renderer = transcript_renderer_id(&warm_host);
    warm_host
        .call_panel_render(&renderer, ctx.clone())
        .expect("warm-up render ok");
    let wkey = warm_host.get_callback_key(&renderer).expect("callback key");
    let wfunc: mlua::Function = warm_host.lua.registry_value(&wkey).expect("registry value");
    let wctx = json_to_lua_value(&warm_host.lua, &ctx).expect("marshal warm ctx");
    let mut warm = std::time::Duration::from_secs(3600);
    for _ in 0..8 {
        let t = std::time::Instant::now();
        let raw: Value = wfunc.call(wctx.clone()).expect("warm render ok");
        render_node_from_lua_value(raw).expect("node ok");
        warm = warm.min(t.elapsed());
    }

    // Cold host: first direct call wraps the whole text.
    let cold_host = make_host_untimed();
    cold_host.load_stdlib().expect("load stdlib ok");
    let ckey = cold_host
        .get_callback_key(&transcript_renderer_id(&cold_host))
        .expect("callback key");
    let cfunc: mlua::Function = cold_host.lua.registry_value(&ckey).expect("registry value");
    let cctx = json_to_lua_value(&cold_host.lua, &ctx).expect("marshal cold ctx");
    let t_cold = std::time::Instant::now();
    let raw: Value = cfunc.call(cctx).expect("cold render ok");
    render_node_from_lua_value(raw).expect("node ok");
    let cold = t_cold.elapsed();

    assert!(
        warm.saturating_mul(5) < cold,
        "warm streaming render should be far cheaper than cold: cold={cold:?} warm={warm:?}"
    );
}

#[test]
fn transcript_panel_keeps_visible_rows_when_scrolled() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 40, "height": 4 },
                    "scroll_offset": 4,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                { "id": "m1", "role": "Assistant", "content": [{ "type": "text", "text": "alpha alpha alpha alpha alpha alpha alpha alpha" }], "created_at": 1 },
                                { "id": "m2", "role": "Assistant", "content": [{ "type": "text", "text": "beta beta beta beta beta beta beta beta" }], "created_at": 2 },
                                { "id": "m3", "role": "Assistant", "content": [{ "type": "text", "text": "gamma gamma gamma gamma gamma gamma gamma gamma" }], "created_at": 3 }
                            ],
                            "streaming": {
                                "text": "",
                                "thinking": "",
                                "tool_uses": [],
                                "waiting": false
                            }
                        }
                    }
                }),
            )
            .expect("panel render ok");

    let text = collect_text(&node);
    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    let json = lua_value_to_json_serde(panel_state).expect("json conversion");

    assert!(
        max_spacer_height(&node) <= 1,
        "virtual spacers must not blank the viewport"
    );
    assert!(
        text.contains("beta") || text.contains("gamma"),
        "scrolled content should stay visible: {text}"
    );
    assert!(
        json["leading_rows"].as_u64().unwrap_or(0) > 0,
        "panel state should track hidden rows: {json}"
    );
}

#[test]
fn transcript_panel_wraps_utf8_text_without_corruption() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 8, "height": 6 },
                    "scroll_offset": 0,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                { "id": "m1", "role": "Assistant", "content": [{ "type": "text", "text": "你好你好你好你好" }], "created_at": 1 }
                            ],
                            "streaming": {
                                "text": "",
                                "thinking": "",
                                "tool_uses": [],
                                "waiting": false
                            }
                        }
                    }
                }),
            )
            .expect("panel render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("你好"),
        "utf8 text should survive wrapping: {text}"
    );
}

#[test]
fn transcript_panel_reports_its_scroll_window_in_panel_state() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    let _node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 40, "height": 3 },
                    "scroll_offset": 2,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                { "id": "m1", "role": "Assistant", "content": [{ "type": "text", "text": "one one one one one one one one" }], "created_at": 1 },
                                { "id": "m2", "role": "Assistant", "content": [{ "type": "text", "text": "two two two two two two two two" }], "created_at": 2 }
                            ],
                            "streaming": {
                                "text": "",
                                "thinking": "",
                                "tool_uses": [],
                                "waiting": false
                            }
                        }
                    }
                }),
            )
            .expect("panel render ok");

    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    let json = lua_value_to_json_serde(panel_state).expect("json conversion");

    // The scroll report is what the runtime derives the share and the
    // scrollbar from: rows of offset, content and viewport.
    assert!(
        json["scroll"]["offset"].is_number(),
        "scroll.offset missing from panel state: {json}"
    );
    assert!(
        json["scroll"]["total"].is_number(),
        "scroll.total missing from panel state: {json}"
    );
    assert!(
        json["scroll"]["viewport"].is_number(),
        "scroll.viewport missing from panel state: {json}"
    );
    assert!(
        json["scroll"]["total"].as_u64().unwrap() > json["scroll"]["viewport"].as_u64().unwrap(),
        "the content overflows the viewport: {json}"
    );
    let (offset, total, viewport) = (
        json["scroll"]["offset"].as_u64().unwrap(),
        json["scroll"]["total"].as_u64().unwrap(),
        json["scroll"]["viewport"].as_u64().unwrap(),
    );
    assert_eq!(
        offset,
        (total - viewport).min(2),
        "the offset clamps: {json}"
    );
}

#[test]
fn transcript_panel_renders_waiting_state_without_messages() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 60, "height": 10 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": {
                    "transcript": {
                        "messages": [],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": true
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(text.contains("Thinking"), "waiting state missing: {text}");
    assert!(
        !text.contains("No messages yet"),
        "waiting state should not render empty transcript card: {text}"
    );
}

#[test]
fn transcript_every_live_tail_has_exactly_one_spacer() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let render = |streaming: serde_json::Value| {
        host.call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 60, "height": 10 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": { "messages": [], "streaming": streaming } }
            }),
        )
        .expect("panel render ok")
    };

    fn trailing_spacers(node: &RenderNode) -> usize {
        let children = match node {
            RenderNode::VStack(stack) => &stack.children,
            other => panic!("expected vstack, got {other:?}"),
        };
        children
            .iter()
            .rev()
            .take_while(|n| matches!(n, RenderNode::Spacer(_)))
            .count()
    }

    let waiting = render(serde_json::json!({
        "text": "", "thinking": "", "tool_uses": [], "waiting": true
    }));
    assert_eq!(
        trailing_spacers(&waiting),
        1,
        "spinner needs breathing room: {waiting:#?}"
    );

    let thinking = render(serde_json::json!({
        "text": "", "thinking": "reasoning", "tool_uses": [], "waiting": false
    }));
    assert_eq!(
        trailing_spacers(&thinking),
        1,
        "thinking needs one spacer: {thinking:#?}"
    );

    let text = render(serde_json::json!({
        "text": "answer", "thinking": "reasoning", "tool_uses": [], "waiting": false
    }));
    assert_eq!(
        trailing_spacers(&text),
        1,
        "assistant prose needs the same tail spacer: {text:#?}"
    );

    let tool = render(serde_json::json!({
        "text": "", "thinking": "", "waiting": false,
        "tool_uses": [{ "id": "c1", "name": "shell", "args": "{\"command\":\"true\"}" }]
    }));
    assert_eq!(
        trailing_spacers(&tool),
        1,
        "live tool cards need the same tail spacer: {tool:#?}"
    );
}

#[test]
fn streaming_blocks_render_text_tool_text_in_order() {
    let host = make_host();
    host.load_stdlib().unwrap();
    // Use the real reducer and serialized snapshot, not a hand-built Lua shape.
    let mut view = rb_client::view::SessionView::default();
    for event in [
        rb_ipc::ServerEvent::AssistantMessageStart,
        rb_ipc::ServerEvent::AssistantTextDelta {
            text: "Before\nfirst".into(),
        },
        rb_ipc::ServerEvent::AssistantToolUseStart {
            id: "c1".into(),
            name: "read_file".into(),
        },
        rb_ipc::ServerEvent::AssistantToolUseDelta {
            id: "c1".into(),
            partial_json: "{\"path\":\"Cargo.toml\"}".into(),
        },
        rb_ipc::ServerEvent::AssistantTextDelta {
            text: "After\nlast".into(),
        },
    ] {
        view.apply(rb_client::client::Incoming::Server(event))
            .unwrap();
    }
    for suffix in ["", " more"] {
        view.apply(rb_client::client::Incoming::Server(
            rb_ipc::ServerEvent::AssistantTextDelta {
                text: suffix.into(),
            },
        ))
        .unwrap();
        let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript", "area": {"width": 80, "height": 40},
                    "scroll_offset": 0, "mode": "normal", "state": {"transcript": view.transcript}
                }),
            )
            .unwrap();
        let text = collect_text(&node);
        assert!(
            text.find("Before").unwrap() < text.find("Read").unwrap(),
            "{text}"
        );
        assert!(
            text.find("Read").unwrap() < text.find("After").unwrap(),
            "{text}"
        );
        assert!(text.contains(&format!("last{suffix}")), "{text}");
        assert_eq!(text.matches("Before").count(), 1, "{text}");
    }
}

#[test]
fn transcript_panel_renders_streaming_tool_use_without_messages() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 60, "height": 10 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": {
                    "transcript": {
                        "messages": [],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [
                                {
                                    "id": "call-1",
                                    "name": "read_file",
                                    "args": "{\"path\":\"Cargo.toml\"}"
                                }
                            ],
                            "waiting": false
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(text.contains("Read"), "streaming tool use missing: {text}");
    assert!(
        !text.contains("No messages yet"),
        "streaming tool use should not render empty transcript card: {text}"
    );
}

#[test]
fn transcript_panel_renders_thinking_spinner_while_waiting() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 40, "height": 6 },
                "scroll_offset": 0,
                "mode": "normal",
                "waiting_ms": 0,
                "state": {
                    "transcript": {
                        "messages": [],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": true
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("Thinking..."),
        "waiting=true should surface the thinking label: {text}"
    );
    assert!(
        !text.contains("No messages yet"),
        "spinner should suppress the empty-transcript placeholder: {text}"
    );
    // The first braille frame from the spinner table.
    assert!(
        text.contains('\u{280B}'),
        "expected the first braille spinner frame in the output: {text}"
    );
}

#[test]
fn transcript_panel_thinking_spinner_follows_the_state_frame() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let render = |frame: Option<&str>| -> String {
        let state = match frame {
            Some(frame) => serde_json::json!({
                "ui": { "spinner": frame },
                "transcript": {
                    "messages": [],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": true }
                }
            }),
            None => serde_json::json!({
                "transcript": {
                    "messages": [],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": true }
                }
            }),
        };
        let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 40, "height": 6 },
                    "scroll_offset": 0,
                    "mode": "normal",
                    "waiting_ms": 0,
                    "state": state,
                }),
            )
            .expect("panel render ok");
        collect_text(&node)
    };

    let first = render(Some("⠋"));
    let later = render(Some("⠸"));
    assert_ne!(
        first, later,
        "the frame the state carries is what shows: {first} vs {later}"
    );
    assert!(render(Some("⠙")).contains('⠙'));
    // No frame in the state yet: the first frame stands in.
    assert!(render(None).contains('⠋'));
}

#[test]
fn statusline_status_segment_follows_the_streaming_state() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    // (active child runs, waiting, tools executing, daemon status, shown, why)
    for (runs, waiting, tools_executing, daemon, want, why) in [
        (
            0,
            true,
            false,
            "streaming",
            "",
            "the model's own work is the transcript's to show, not the line's",
        ),
        (
            3,
            false,
            false,
            "ready",
            "agents: 3",
            "running children are a state the line holds",
        ),
        (
            0,
            false,
            false,
            "ready",
            "",
            "daemon 'ready' is the runtime's quiescent state: the status says nothing",
        ),
        (
            0,
            false,
            false,
            "approval required",
            "",
            "a daemon event is the transcript's, not a standing state of the line",
        ),
        // After a tool call finishes `tools_executing` stays set while the
        // model is re-queried. The stale "tool ran: ..." must not show.
        (
            0,
            false,
            true,
            "tool ran: read_file",
            "",
            "the last event of the daemon never stands on the line",
        ),
        (
            0,
            false,
            false,
            "cancelling\u{2026}",
            "cancelling\u{2026}",
            "a cancel under way is a standing state",
        ),
    ] {
        let render = host
            .call_statusline_segment(
                "statusline.segment.status.render",
                serde_json::json!({
                    "runs": { "active_count": runs },
                    "transcript": {
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": waiting,
                            "tools_executing": tools_executing,
                        }
                    },
                    "daemon": { "status": daemon, "connected": true },
                }),
            )
            .expect("status segment renders");
        assert_eq!(render.text, want, "{why}");
    }
}

#[test]
fn transcript_panel_renders_spinner_during_post_tool_inference() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 40, "height": 6 },
                "scroll_offset": 0,
                "mode": "normal",
                "waiting_ms": 0,
                "state": {
                    "transcript": {
                        "messages": [],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false,
                            "tools_executing": true,
                        }
                    }
                }
            }),
        )
        .expect("transcript panel renders");
    let text = collect_text(&node);
    assert!(
        text.contains("Thinking..."),
        "tools_executing should keep the thinking spinner on screen: {text}"
    );
}

#[test]
fn transcript_panel_shows_spawn_dispatch_and_await_activity() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    for (streaming, label) in [
        (
            serde_json::json!({ "tool_uses": [{ "id": "call", "name": "spawn", "args": "" }] }),
            "Preparing tools...",
        ),
        (
            serde_json::json!({ "tools_executing": true, "pending_tools": ["call"] }),
            "Running tools...",
        ),
    ] {
        let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 80, "height": 12 },
                    "scroll_offset": 0,
                    "mode": "insert",
                    "waiting_ms": 0,
                    "state": { "transcript": { "messages": [], "streaming": streaming } },
                }),
            )
            .expect("transcript panel renders");
        let text = collect_text(&node);
        assert!(text.contains(label), "{text}");
        assert!(
            text.contains("⠋"),
            "dispatch and await should animate: {text}"
        );
    }
}

#[test]
fn transcript_panel_hides_spinner_while_approval_pending() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 40, "height": 6 },
                "scroll_offset": 0,
                "mode": "normal",
                "waiting_ms": 0,
                "state": {
                    "approval": {
                        "batch": [ { "approval_id": "a1", "tool_name": "shell" } ]
                    },
                    "transcript": {
                        "messages": [],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false,
                            "tools_executing": true,
                        }
                    }
                }
            }),
        )
        .expect("transcript panel renders");
    let text = collect_text(&node);
    assert!(
        !text.contains("Thinking..."),
        "a pending approval must suppress the thinking spinner: {text}"
    );
}

// The streaming block must render exactly as it will once committed: the
// ● prose bullet appears WHILE streaming, and each streamed row carries the
// same 1-column gutter committed rows get — otherwise the commit frame
// visibly re-flows.
#[test]
fn streaming_text_carries_assistant_header_and_gutter() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let render = |messages: serde_json::Value, streaming_text: &str| {
        host.call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 40, "height": 12 },
                "scroll_offset": 0,
                "mode": "insert",
                "state": {
                    "transcript": {
                        "messages": messages,
                        "streaming": {
                            "text": streaming_text,
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false,
                        }
                    }
                }
            }),
        )
        .expect("transcript panel renders")
    };

    // Streaming after a user turn: header present while streaming.
    let user_msg = serde_json::json!([
        { "id": "m1", "role": "User",
          "content": [{ "type": "text", "text": "hi" }], "created_at": 1 }
    ]);
    let streaming_node = render(user_msg.clone(), "partial reply");
    let streaming_text = collect_text(&streaming_node);
    assert!(
        streaming_text.contains("\u{25cf} partial reply"),
        "streaming text must already carry its \u{25cf} bullet: {streaming_text}"
    );

    // The committed form must be char-for-char identical for the shared rows.
    let committed = serde_json::json!([
        { "id": "m1", "role": "User",
          "content": [{ "type": "text", "text": "hi" }], "created_at": 1 },
        { "id": "m2", "role": "Assistant",
          "content": [{ "type": "text", "text": "partial reply" }], "created_at": 2 }
    ]);
    let committed_node = render(committed, "");
    let committed_text = collect_text(&committed_node);
    let streaming_lines: Vec<&str> = streaming_text.lines().collect();
    let committed_lines: Vec<&str> = committed_text.lines().collect();
    for line in &streaming_lines {
        assert!(
            committed_lines.contains(line),
            "streaming row {line:?} must appear unchanged after commit;\nstreaming: {streaming_lines:?}\ncommitted: {committed_lines:?}"
        );
    }

    // Mid-turn continuation: the streamed follow-up carries its own bullet,
    // same as the committed prose before it.
    // Fresh ids: the panel caches rendered rows per message id (content is
    // immutable in real sessions), so reusing m1/m2 would replay stale rows.
    let mid_turn = serde_json::json!([
        { "id": "m3", "role": "User",
          "content": [{ "type": "text", "text": "hi" }], "created_at": 1 },
        { "id": "m4", "role": "Assistant",
          "content": [{ "type": "text", "text": "first part" }], "created_at": 2 }
    ]);
    let node = render(mid_turn, "second part");
    let text = collect_text(&node);
    assert!(
        text.contains("\u{25cf} first part") && text.contains("\u{25cf} second part"),
        "each prose block (committed and streaming) carries its own bullet: {text}"
    );
}

#[test]
fn transcript_panel_resets_panel_state_when_empty() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 40, "height": 3 },
                    "scroll_offset": 2,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                { "id": "m1", "role": "Assistant", "content": [{ "type": "text", "text": "one\ntwo\nthree" }], "created_at": 1 }
                            ],
                            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                        }
                    }
                }),
            )
            .expect("initial panel render ok");

    host.call_panel_render(
        &transcript_renderer_id(&host),
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 40, "height": 4 },
            "scroll_offset": 2,
            "mode": "normal",
            "state": {
                "transcript": {
                    "messages": [],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                }
            }
        }),
    )
    .expect("empty panel render ok");

    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    let json = lua_value_to_json_serde(panel_state).expect("json conversion");

    assert_eq!(json["scroll"]["offset"].as_u64(), Some(0));
    assert_eq!(json["leading_rows"].as_u64(), Some(0));
    assert_eq!(json["trailing_rows"].as_u64(), Some(0));
    // The report carries no content to scroll: no overflow, so the runtime
    // shows no bar and clears the share in the state table.
    assert!(
        json["scroll"]["total"].as_u64().unwrap() <= json["scroll"]["viewport"].as_u64().unwrap(),
        "an empty transcript does not overflow: {json}"
    );
}

#[test]
fn team_messages_panel_renders_team_message_view_shape() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &team_messages_renderer_id(&host),
            serde_json::json!({
                "panel_id": "team_messages",
                "area": { "width": 60, "height": 10 },
                "mode": "normal",
                "state": {
                    "teams": {
                        "by_id": {
                            "team-1": { "id": "team-1", "name": "Alpha" }
                        },
                        "messages": [
                            {
                                "id": "msg-1",
                                "team_id": "team-1",
                                "from": "agent-a",
                                "body": "hello from the team",
                                "kind": "status"
                            }
                        ]
                    }
                }
            }),
        )
        .expect("team messages render ok");

    let text = collect_text(&node);
    assert!(text.contains("Alpha"), "team heading missing: {text}");
    assert!(text.contains("agent-a"), "sender missing: {text}");
    assert!(
        text.contains("hello from the team"),
        "message body missing: {text}"
    );
}

#[test]
fn transcript_panel_renders_streaming_and_unknown_block_fallback() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let renderer_id = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };

    let node = host
        .call_panel_render(
            &renderer_id,
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": {
                    "transcript": {
                        "messages": [
                            {
                                "id": "m1",
                                "role": "Assistant",
                                "content": [
                                    {
                                        "type": "pipeline_event",
                                        "summary": "pipeline event",
                                        "payload": { "node": "review" }
                                    },
                                    {
                                        "type": "mystery_block",
                                        "summary": "mystery block",
                                        "payload": { "raw": true }
                                    }
                                ],
                                "created_at": 0
                            }
                        ],
                        "streaming": {
                            "text": "stream text",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false
                        }
                    }
                }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("stream text"),
        "streaming text missing: {text}"
    );
    assert!(
        text.contains("mystery block"),
        "unknown block fallback missing: {text}"
    );
}

#[test]
fn transcript_panel_skips_empty_and_whitespace_only_thinking_blocks() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let renderer_id = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };

    for (what, thinking) in [("empty", ""), ("whitespace-only", " \n ")] {
        let node = host
            .call_panel_render(
                &renderer_id,
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 80, "height": 24 },
                    "scroll_offset": 0,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                {
                                    "id": "m1",
                                    "role": "Assistant",
                                    "content": [
                                        { "type": "thinking", "thinking": thinking },
                                        { "type": "text", "text": "hello" }
                                    ],
                                    "created_at": 0
                                }
                            ],
                            "streaming": {
                                "text": "",
                                "thinking": "",
                                "tool_uses": [],
                                "waiting": false
                            }
                        }
                    }
                }),
            )
            .expect("panel render ok");

        let text = collect_text(&node);
        assert!(
            !text.contains("thinking"),
            "{what} thinking block should be skipped: {text}"
        );
        assert!(
            text.contains("hello"),
            "{what}: assistant text missing: {text}"
        );
        assert!(
            !text.contains("unknown content block"),
            "{what} thinking block should not fall back to unknown content: {text}"
        );
        assert!(
            !text.contains("(no preview)"),
            "{what} thinking block should not emit fallback detail: {text}"
        );
    }
}

#[test]
fn transcript_panel_uses_real_thinking_text_field() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let renderer_id = {
        let panels = host.registries.panels.lock().unwrap();
        panels
            .get("transcript")
            .and_then(|panel| panel.renderer_id.clone())
            .expect("transcript panel renderer")
    };

    // Thinking blocks now fold closed by default, so without an explicit
    // open override the panel shows the collapsed summary, not the text.
    let render_with_folds = |folds: serde_json::Value| {
        host.call_panel_render(
            &renderer_id,
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 24 },
                "scroll_offset": 0,
                "mode": "normal",
                "folds": folds,
                "state": {
                    "transcript": {
                        "messages": [
                            {
                                "id": "m1",
                                "role": "Assistant",
                                "content": [
                                    { "type": "thinking", "text": "Earlier thought.\nThe user said hi." },
                                    { "type": "text", "text": "Hi there!" }
                                ],
                                "created_at": 0
                            }
                        ],
                        "streaming": {
                            "text": "",
                            "thinking": "",
                            "tool_uses": [],
                            "waiting": false
                        }
                    }
                }
            }),
        )
        .expect("panel render ok")
    };

    // Default (collapsed): one line with the label and the latest thinking
    // text, assistant text still visible.
    let collapsed = collect_text(&render_with_folds(serde_json::json!({})));
    assert!(
        collapsed.contains("Thinking  The user said hi."),
        "collapsed thinking line missing: {collapsed}"
    );
    assert!(
        !collapsed.contains("Earlier thought."),
        "collapsed thinking should hide the earlier lines: {collapsed}"
    );
    assert!(
        collapsed.contains("Hi there!"),
        "assistant text missing: {collapsed}"
    );

    // Opened via a fold override (fold_id = "m1:1"): full text shown.
    let opened = collect_text(&render_with_folds(serde_json::json!({ "m1:1": true })));
    assert!(
        opened.contains("Earlier thought.") && opened.contains("The user said hi."),
        "opened thinking text missing: {opened}"
    );
    assert!(
        opened.contains("Hi there!"),
        "assistant text missing: {opened}"
    );
}

#[test]
fn tool_use_renderer_serializes_table_input() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "read_file",
                "status": "pending",
                "input": { "path": "src/main.rs", "limit": 10 }
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("src/main.rs"),
        "tool input path missing: {text}"
    );
    assert!(
        !text.contains("table: 0x"),
        "tool input leaked Lua table pointer: {text}"
    );
}

fn render_tool_use(host: &UiLuaHost, input: serde_json::Value, name: &str) -> String {
    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({ "name": name, "input": input }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");
    collect_text(&node)
}

fn render_search_result(
    host: &UiLuaHost,
    tool: &str,
    input: serde_json::Value,
    output: &str,
    open: bool,
) -> String {
    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "tool_use_id": "c1",
                "tool_name": tool,
                "input": input,
                "output": output,
                "is_error": false
            }),
            serde_json::json!({ "fold": { "foldable": true, "open": open, "fold_type": tool } }),
        )
        .expect("search result render ok");
    collect_text(&node)
}

#[test]
fn grep_and_glob_cards_are_foldable_and_collapsed_by_default() {
    let host = make_host();
    host.load_stdlib().expect("load stdlib ok");

    host.call_panel_render(
        &transcript_renderer_id(&host),
        serde_json::json!({
            "panel_id": "transcript",
            "area": { "width": 80, "height": 24 },
            "scroll_offset": 0,
            "mode": "normal",
            "transcript_cursor": "g1",
            "folds": {},
            "state": {
                "transcript": {
                    "messages": [
                        { "id": "a1", "role": "Assistant", "content": [
                            { "type": "tool_use", "id": "g1", "name": "grep", "input": { "pattern": "x" } },
                            { "type": "tool_use", "id": "g2", "name": "glob", "input": { "pattern": "*.rs" } }
                        ], "created_at": 1 },
                        { "id": "r1", "role": "User", "content": [
                            { "type": "tool_result", "tool_use_id": "g1", "tool_name": "grep",
                              "input": { "pattern": "x" }, "output": "a.rs\nb.rs" },
                            { "type": "tool_result", "tool_use_id": "g2", "tool_name": "glob",
                              "input": { "pattern": "*.rs" }, "output": "a.rs\nb.rs" }
                        ], "created_at": 2 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                }
            }
        }),
    )
    .expect("panel render ok");

    let panel_state = host
        .lua
        .load(r#"return rb.ui.state.get_panel("transcript")"#)
        .eval::<Value>()
        .expect("panel state eval");
    let json = lua_value_to_json_serde(panel_state).expect("json conversion");
    let item_map = json["item_map"].as_array().expect("item_map is an array");
    for (id, kind) in [("g1", "grep"), ("g2", "glob")] {
        let item = item_map
            .iter()
            .find(|e| e["item_id"] == id)
            .unwrap_or_else(|| panic!("{kind} item present"));
        assert_eq!(item["foldable"], true, "{kind}");
        assert_eq!(item["fold_type"], kind);
        assert_eq!(item["open"], false, "{kind} collapses by default");
    }
}

#[test]
fn agent_tool_results_collapse_by_default_and_expand_without_losing_output() {
    for tool in ["spawn", "wait", "spawn_cancel"] {
        for output in [
            (0..50)
                .map(|i| format!("agent result row {i}\n"))
                .collect::<String>(),
            format!("{}final-agent-result", "long result ".repeat(80)),
        ] {
            let host = make_host();
            host.load_stdlib().expect("load stdlib ok");
            for open in [false, true] {
                let folds = if open {
                    serde_json::json!({ "agent-call": true })
                } else {
                    serde_json::json!({})
                };
                // A cold history builds in time slices, so a loaded machine
                // needs more than one frame.
                let node = completed_transcript_render(
                    &host,
                    &transcript_renderer_id(&host),
                    serde_json::json!({
                        "panel_id": "transcript",
                        "area": { "width": 80, "height": 200 },
                        "scroll_offset": 0,
                        "mode": "normal",
                        "folds": folds,
                        "state": { "transcript": {
                            "messages": [
                                { "id": "a1", "role": "Assistant", "content": [
                                    { "type": "tool_use", "id": "agent-call", "name": tool,
                                      "input": { "agent": "explore" } }
                                ], "created_at": 1 },
                                { "id": "r1", "role": "User", "content": [
                                    { "type": "tool_result", "tool_use_id": "agent-call",
                                      "tool_name": tool, "output": output }
                                ], "created_at": 2 }
                            ],
                            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                        } }
                    }),
                );
                let text = collect_text(&node);
                let tail = if output.contains('\n') {
                    "agent result row 49"
                } else {
                    "final-agent-result"
                };
                assert_eq!(text.contains(tail), open, "{tool}, open={open}: {text}");
                if output.contains('\n') {
                    assert_eq!(text.contains("agent result row 25"), open, "{tool}: {text}");
                }
                if !open {
                    assert!(text.contains("to expand"), "{tool}: {text}");
                }
                let state = host
                    .lua
                    .load(r#"return rb.ui.state.get_panel("transcript")"#)
                    .eval::<Value>()
                    .expect("panel state");
                let state = lua_value_to_json_serde(state).expect("state json");
                let item = state["item_map"]
                    .as_array()
                    .expect("items")
                    .iter()
                    .find(|item| item["item_id"] == "agent-call")
                    .expect("agent item");
                assert_eq!(item["foldable"], true, "{tool}");
                assert_eq!(item["open"], open, "{tool}");
            }
        }
    }
}

#[test]
fn grep_and_glob_cards_have_compact_labels_and_headers() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let grep = render_tool_use(
        &host,
        serde_json::json!({
            "pattern": "fn main", "path": "src", "glob": "*.rs",
            "output_mode": "content", "case_insensitive": true
        }),
        "grep",
    );
    assert!(grep.contains("Search"), "label missing: {grep}");
    assert!(grep.contains("fn main"), "pattern missing: {grep}");
    assert!(grep.contains("in src"), "path missing: {grep}");
    assert!(grep.contains("*.rs"), "glob missing: {grep}");
    assert!(grep.contains("lines"), "mode missing: {grep}");
    assert!(!grep.contains("output_mode"), "raw args leaked: {grep}");

    let glob = render_tool_use(
        &host,
        serde_json::json!({ "pattern": "**/*.rs", "path": "src" }),
        "glob",
    );
    assert!(glob.contains("List"), "label missing: {glob}");
    assert!(glob.contains("**/*.rs"), "pattern missing: {glob}");
    assert!(glob.contains("in src"), "path missing: {glob}");
}

#[test]
fn web_search_card_names_the_query() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let card = render_tool_use(
        &host,
        serde_json::json!({"query":"Rust release notes","count":3}),
        "web_search",
    );
    assert!(
        card.contains("Web search") && card.contains("Rust release notes"),
        "{card}"
    );
    assert!(!card.contains("count"), "{card}");
}

#[test]
fn web_fetch_card_has_a_label_and_leads_with_the_url() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let plain = render_tool_use(
        &host,
        serde_json::json!({ "url": "https://docs.rs/serde", "format": "markdown" }),
        "web_fetch",
    );
    assert!(plain.contains("Fetch"), "label missing: {plain}");
    assert!(
        plain.contains("https://docs.rs/serde"),
        "url missing: {plain}"
    );
    assert!(!plain.contains("format"), "raw args leaked: {plain}");

    let asked = render_tool_use(
        &host,
        serde_json::json!({
            "url": "https://docs.rs/serde",
            "prompt": "which   derive\nattributes exist?"
        }),
        "web_fetch",
    );
    assert!(
        asked.contains("ask: which derive attributes exist?"),
        "question missing: {asked}"
    );

    let html = render_tool_use(
        &host,
        serde_json::json!({ "url": "https://example.com", "format": "html" }),
        "web_fetch",
    );
    assert!(html.contains("(html)"), "format missing: {html}");
}

#[test]
fn grep_result_collapses_to_a_count_and_expands_to_rows() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let files = "a.rs\nsrc/b.rs\nsrc/c.rs";
    let collapsed = render_search_result(
        &host,
        "grep",
        serde_json::json!({"pattern": "x"}),
        files,
        false,
    );
    assert!(collapsed.contains("3 files"), "{collapsed}");
    assert!(collapsed.contains("za to expand"), "{collapsed}");
    assert!(!collapsed.contains("src/b.rs"), "{collapsed}");
    let open = render_search_result(
        &host,
        "grep",
        serde_json::json!({"pattern": "x"}),
        files,
        true,
    );
    assert!(open.contains("3 files"), "{open}");
    assert!(
        open.contains("src/b.rs") && open.contains("src/c.rs"),
        "{open}"
    );

    let content = "a.rs:1:x\na.rs-2-ctx\n--\nb.rs:9:x";
    let summary = render_search_result(
        &host,
        "grep",
        serde_json::json!({"pattern": "x", "output_mode": "content"}),
        content,
        false,
    );
    assert!(summary.contains("2 matching lines in 2 files"), "{summary}");

    let counts = render_search_result(
        &host,
        "grep",
        serde_json::json!({"pattern": "x", "output_mode": "count"}),
        "a.rs:4\nb.rs:1",
        false,
    );
    assert!(counts.contains("5 matching lines in 2 files"), "{counts}");
}

#[test]
fn search_results_flag_truncation_and_empty_results() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let truncated = render_search_result(
        &host,
        "glob",
        serde_json::json!({"pattern": "*.rs"}),
        "a.rs\nb.rs\n\n[truncated: showing the 200 newest of 250 files. Narrow the pattern.]",
        false,
    );
    assert!(truncated.contains("2 files (truncated)"), "{truncated}");

    // The daemon's transcript cap inserts its own note between a head and a
    // tail. It is a note, not a result.
    let capped = render_search_result(
        &host,
        "glob",
        serde_json::json!({"pattern": "*.rs"}),
        "a.rs\nb.rs\n[tool output truncated: 40.0 KB total, showing first 20.0 KB and last 10.0 KB; full output saved to /x/y]\nc.rs",
        false,
    );
    assert!(capped.contains("3 files (truncated)"), "{capped}");

    let none = render_search_result(
        &host,
        "grep",
        serde_json::json!({"pattern": "x"}),
        "No matches found.",
        false,
    );
    assert!(none.contains("No matches found"), "{none}");
    assert!(!none.contains("za to expand"), "{none}");
    let none = render_search_result(
        &host,
        "glob",
        serde_json::json!({"pattern": "x"}),
        "No files found.",
        true,
    );
    assert!(none.contains("No files found"), "{none}");
}

#[test]
fn tool_use_renderer_inlines_preview_diff() {
    // When a tool_use block carries a `preview` payload, the
    // tool_use card must render it inline so the user sees the
    // diff before the approval prompt fires.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let preview = "replaced 1 occurrence in /tmp/foo.txt\n\
                       @@edit_file@@\n\
                       /tmp/foo.txt +1 -1\n\
                       @ -1,3 +1,3 @\n\
                        1\talpha\n\
                       -2\tbeta\n\
                       +2\tBETA\n\
                        3\tgamma";

    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "edit_file",
                "status": "pending",
                "input": { "path": "/tmp/foo.txt", "old_string": "beta", "new_string": "BETA" },
                "preview": preview,
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    let text = collect_text(&node);

    // The sentinel marker is parsed away, not surfaced raw.
    assert!(
        !text.contains("@@edit_file@@"),
        "diff marker leaked into tool_use output: {text}"
    );
    // The summary line above the marker is also stripped (the diff
    // header carries the same info).
    assert!(
        !text.contains("replaced 1 occurrence"),
        "summary leaked into tool_use output: {text}"
    );
    // The diff content is visible inline.
    assert!(text.contains("+1 -1"), "diff header missing: {text}");
    assert!(text.contains("alpha"), "context row missing: {text}");
    assert!(text.contains("beta"), "deletion row missing: {text}");
    assert!(text.contains("BETA"), "insertion row missing: {text}");
    // Args summary still present.
    assert!(text.contains("/tmp/foo.txt"), "input args missing: {text}");
}

#[test]
fn diff_and_write_rows_sit_under_the_tool_name_like_its_result() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let render = |block: serde_json::Value| {
        let node = host
            .call_renderer(
                "renderer.content.tool_use.render",
                block,
                serde_json::json!({ "fold": { "open": true } }),
            )
            .expect("tool_use render ok");
        collect_text(&node)
    };

    let diff = render(serde_json::json!({
        "name": "edit_file",
        "status": "pending",
        "input": { "path": "/tmp/foo.txt", "old_string": "beta", "new_string": "BETA" },
        "preview": "@@edit_file@@\n/tmp/foo.txt +1 -2\n@ -1,3 +1,3 @\n 1\talpha\n-2\tbeta\n+2\tBETA",
    }));
    let rows: Vec<&str> = diff.lines().skip(1).collect();
    assert!(!rows.is_empty(), "{diff}");
    for row in &rows {
        assert!(
            row.starts_with("  "),
            "a diff row is flush left: {row:?}\n{diff}"
        );
    }
    // The path and the counts share a row.
    assert!(rows[0].contains("/tmp/foo.txt  +1 -2"), "{diff}");

    let write = render(serde_json::json!({
        "name": "write_file",
        "status": "pending",
        "input": { "path": "/tmp/new.txt", "content": "hello\nworld\n" },
    }));
    for row in write.lines().skip(1) {
        assert!(
            row.starts_with("  + "),
            "a preview row is flush left: {row:?}\n{write}"
        );
    }
}

#[test]
fn tool_use_renderer_without_preview_omits_diff_rows() {
    // Sanity: tools without a `preview` payload (the common case)
    // continue to render only the args summary.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "read_file",
                "status": "pending",
                "input": { "path": "src/main.rs" }
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    let text = collect_text(&node);
    assert!(text.contains("src/main.rs"), "input path missing: {text}");
    assert!(
        !text.contains("@@edit_file@@"),
        "spurious diff marker in non-preview render: {text}"
    );
}

#[test]
fn file_mention_renderer_is_a_connector_line() {
    // @-mentions render as a tool-style "⎿ path (N lines)" connector
    // line, not a bordered card.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.file_mention.render",
            serde_json::json!({
                "type": "file_mention",
                "path": "AGENTS.md",
                "line_count": 128,
                "truncated": false,
                "original_bytes": 4096
            }),
            serde_json::json!({}),
        )
        .expect("file_mention render ok");

    let text = collect_text(&node);
    assert!(text.contains('⎿'), "connector glyph missing: {text}");
    assert!(
        text.contains("Included AGENTS.md"),
        "expected 'Included <path>': {text}"
    );
    assert!(text.contains("128 lines"), "line count missing: {text}");
}

#[test]
fn file_mention_renderer_marks_truncated() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.file_mention.render",
            serde_json::json!({
                "type": "file_mention",
                "path": "big.rs",
                "line_count": 2000,
                "truncated": true,
                "original_bytes": 999999
            }),
            serde_json::json!({}),
        )
        .expect("file_mention render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("truncated"),
        "truncated marker missing: {text}"
    );
}

#[test]
fn transcript_renders_mentions_below_user_message_in_order() {
    // Mention blocks are stored first (for the model), but must render
    // as connector lines *beneath* the typed message, one per file.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
            .call_panel_render(
                &transcript_renderer_id(&host),
                serde_json::json!({
                    "panel_id": "transcript",
                    "area": { "width": 80, "height": 24 },
                    "scroll_offset": 0,
                    "mode": "normal",
                    "state": {
                        "transcript": {
                            "messages": [
                                {
                                    "id": "m1",
                                    "role": "User",
                                    "content": [
                                        { "type": "file_mention", "path": "a.rs",
                                          "line_count": 42, "truncated": false, "original_bytes": 1 },
                                        { "type": "file_mention", "path": "b.rs",
                                          "line_count": 88, "truncated": false, "original_bytes": 1 },
                                        { "type": "text", "text": "compare these configs" }
                                    ],
                                    "created_at": 0
                                }
                            ],
                            "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                        }
                    }
                }),
            )
            .expect("panel render ok");

    let text = collect_text(&node);
    let msg_at = text
        .find("compare these configs")
        .expect("typed text rendered");
    let a_at = text.find("a.rs").expect("a.rs mention line rendered");
    let b_at = text.find("b.rs").expect("b.rs mention line rendered");
    // Typed message renders above both mention connector lines.
    assert!(
        msg_at < a_at && msg_at < b_at,
        "mentions must render below the message: {text}"
    );
    assert!(
        text.contains('⎿'),
        "connector glyph missing for mentions: {text}"
    );
}

#[test]
fn auto_approval_labels_the_executed_command_with_reviewer() {
    let host = make_host();
    host.load_stdlib().unwrap();
    let render = |ctx| {
        collect_text(&host.call_renderer(
        "renderer.content.tool_use.render",
        serde_json::json!({"id":"call", "name":"shell", "input":{"command":"cargo test"}}),
        ctx,
    ).unwrap())
    };
    let text = render(
        serde_json::json!({"result":{"display":{"auto_approval":{"reviewer":"review-provider/review-model"}}}}),
    );
    assert!(text.contains("cargo test"));
    assert!(text.contains("Auto-classifier approved"));
    assert!(text.contains("review-provider/review-model"));
    assert!(!render(serde_json::json!({})).contains("Auto-classifier approved"));
}

#[test]
fn tool_result_renderer_uses_output_field() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "tool_use_id": "call_1",
                "output": "[package]\nname = \"rustbucket\"",
                "is_error": false
            }),
            serde_json::json!({}),
        )
        .expect("tool_result render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("[package]"),
        "tool result output missing: {text}"
    );
    assert!(
        text.contains("rustbucket"),
        "tool result output missing: {text}"
    );
}

#[test]
fn shell_result_collapse_truncates_single_long_line() {
    // A one-line minified-JSON response must still visibly collapse:
    // the collapsed preview caps characters per line, not just lines.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let long_line = format!("{{\"data\":\"{}\"}}", "x".repeat(600));
    let output = format!("status: 0\nstdout:\n{long_line}\n\nstderr:\n<empty>");
    let render = |open: bool| {
        collect_text(
            &host
                .call_renderer(
                    "renderer.content.tool_result.render",
                    serde_json::json!({
                        "tool_use_id": "c1",
                        "tool_name": "shell",
                        "output": output,
                        "is_error": false
                    }),
                    serde_json::json!({ "fold": { "foldable": true, "open": open, "fold_type": "shell" } }),
                )
                .expect("shell result render ok"),
        )
    };

    let collapsed = render(false);
    assert!(
        collapsed.contains("za to expand"),
        "collapsed single-line output must be visibly truncated: {collapsed}"
    );
    assert!(
        !collapsed.contains(&long_line),
        "collapsed view must not contain the full line: {collapsed}"
    );

    let expanded = render(true);
    assert!(
        expanded.contains(&long_line),
        "expanded view must contain the full line: {expanded}"
    );
    assert_ne!(collapsed, expanded, "fold toggle must change the rendering");
}

#[test]
fn tool_result_renderer_formats_edit_file_diff() {
    // After the edit diff UX improvement, the tool_result card for
    // edit_file shows only the compact summary line — the full diff
    // was already displayed in the tool_use preview card.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let payload = "replaced 1 occurrence in /tmp/foo.txt\n\
                       @@edit_file@@\n\
                       /tmp/foo.txt +1 -1\n\
                       @ -1,3 +1,3 @\n\
                        1\talpha\n\
                       -2\tbeta\n\
                       +2\tBETA\n\
                        3\tgamma";

    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "tool_use_id": "call_2",
                "tool_name": "edit_file",
                "output": payload,
                "is_error": false
            }),
            serde_json::json!({}),
        )
        .expect("tool_result render ok");

    let text = collect_text(&node);

    // The sentinel marker is consumed.
    assert!(
        !text.contains("@@edit_file@@"),
        "diff marker leaked into rendered output: {text}"
    );
    // Only the summary line is shown — NOT the full diff rows.
    assert!(
        text.contains("replaced 1 occurrence in /tmp/foo.txt"),
        "summary missing: {text}"
    );
    // Diff rows should NOT appear in the tool_result card.
    assert!(
        !text.contains("+1 -1"),
        "diff header should not appear in tool_result: {text}"
    );
    assert!(
        !text.contains("beta"),
        "diff deletion row should not appear in tool_result: {text}"
    );
    assert!(
        !text.contains("BETA"),
        "diff insertion row should not appear in tool_result: {text}"
    );
}

#[test]
fn tool_result_renderer_detects_diff_by_marker_when_tool_name_missing() {
    // Sessions persisted before tool_name was added still get
    // the summary-only rendering via the embedded sentinel.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let payload = "summary\n@@edit_file@@\nf +1 -0\n+1\tx";
    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "tool_use_id": "call_3",
                "output": payload,
                "is_error": false
            }),
            serde_json::json!({}),
        )
        .expect("tool_result render ok");

    let text = collect_text(&node);
    assert!(!text.contains("@@edit_file@@"), "marker leaked: {text}");
    // Only the summary line is shown.
    assert!(text.contains("summary"), "summary missing: {text}");
    // Diff details should NOT appear.
    assert!(
        !text.contains("+1 -0"),
        "diff header should not appear in tool_result: {text}"
    );
    assert!(
        !text.contains("x"),
        "diff insertion row should not appear in tool_result: {text}"
    );
}

#[test]
fn tool_result_truncates_long_output_head_and_tail() {
    // Long output keeps the head and the tail, eliding the middle
    // with a count, so a wall of `npm install` spew can't bury the
    // command's result.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let mut lines = Vec::new();
    for i in 1..=40 {
        lines.push(format!("row{i:02}"));
    }
    let node = host
        .call_renderer(
            "renderer.content.tool_result.render",
            serde_json::json!({
                "tool_use_id": "c",
                "output": lines.join("\n"),
                "is_error": false
            }),
            serde_json::json!({}),
        )
        .expect("tool_result render ok");

    let text = collect_text(&node);
    assert!(text.contains('⎿'), "connector glyph missing: {text}");
    assert!(text.contains("row01"), "head missing: {text}");
    assert!(text.contains("row40"), "tail missing: {text}");
    assert!(
        text.contains("lines hidden"),
        "truncation note missing: {text}"
    );
    assert!(
        !text.contains("row20"),
        "middle line should be elided: {text}"
    );
}

#[test]
fn tool_result_preserves_tab_and_space_indentation() {
    // Regression: tabs used to render as zero width, cramming output
    // to the left. They must expand and leading whitespace survive
    // wrapping in the live panel.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 60, "height": 40 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [
                        { "id": "t1", "role": "Tool", "content": [
                            { "type": "tool_result", "tool_use_id": "c", "is_error": false,
                              "output": "top\n\ttabbed\n        spaced" }
                        ], "created_at": 1 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                } }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    let tab_line = text
        .lines()
        .find(|l| l.contains("tabbed"))
        .expect("tabbed line");
    let space_line = text
        .lines()
        .find(|l| l.contains("spaced"))
        .expect("spaced line");
    let indent = |l: &str| l.len() - l.trim_start().len();
    // 4-col continuation gutter + the line's own indentation: both
    // must sit well past the gutter rather than collapsing to it.
    assert!(
        indent(tab_line) >= 8,
        "tab indentation collapsed: {tab_line:?}"
    );
    assert!(
        indent(space_line) >= 8,
        "space indentation lost: {space_line:?}"
    );
}

#[test]
fn transcript_nests_result_under_call_dropping_tool_header() {
    // A tool_result must render directly beneath its matching call,
    // with no standalone `◀ tool` role section in between.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 40 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [
                        { "id": "a1", "role": "Assistant", "content": [
                            { "type": "tool_use", "id": "c1", "name": "shell",
                              "input": { "command": "cat a.rs" } }
                        ], "created_at": 1 },
                        { "id": "t1", "role": "Tool", "content": [
                            { "type": "tool_result", "tool_use_id": "c1",
                              "is_error": false, "output": "status: 0\nhello" }
                        ], "created_at": 2 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                } }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(text.contains("cat a.rs"), "call header missing: {text}");
    assert!(text.contains("hello"), "result body missing: {text}");
    // No standalone tool role section.
    for line in text.lines() {
        assert!(
            line.trim() != "◀ tool",
            "standalone tool role header should be gone: {text}"
        );
    }
    // Result renders after its call.
    let call_at = text.find("cat a.rs").unwrap();
    let result_at = text.find("hello").unwrap();
    assert!(call_at < result_at, "result should follow its call: {text}");
}

#[test]
fn transcript_correlates_parallel_results_by_id() {
    // Two parallel calls; results arrive in REVERSED order. Each result
    // must nest under the call sharing its id, never by position.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 60 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [
                        { "id": "a1", "role": "Assistant", "content": [
                            { "type": "tool_use", "id": "ca", "name": "shell",
                              "input": { "command": "echo AYE" } },
                            { "type": "tool_use", "id": "cb", "name": "shell",
                              "input": { "command": "echo BEE" } }
                        ], "created_at": 1 },
                        { "id": "t1", "role": "Tool", "content": [
                            { "type": "tool_result", "tool_use_id": "cb",
                              "is_error": false, "output": "OUT_BEE" },
                            { "type": "tool_result", "tool_use_id": "ca",
                              "is_error": false, "output": "OUT_AYE" }
                        ], "created_at": 2 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                } }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    let aye_call = text.find("echo AYE").expect("AYE call");
    let aye_out = text.find("OUT_AYE").expect("AYE result");
    let bee_call = text.find("echo BEE").expect("BEE call");
    let bee_out = text.find("OUT_BEE").expect("BEE result");
    // AYE's output sits under AYE's call (before BEE's call).
    assert!(aye_call < aye_out, "AYE result not under its call: {text}");
    assert!(
        aye_out < bee_call,
        "AYE result leaked past BEE call: {text}"
    );
    assert!(bee_call < bee_out, "BEE result not under its call: {text}");
}

#[test]
fn transcript_keeps_orphan_result_visible() {
    // A result with no matching call must still render rather than vanish.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 60, "height": 20 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [
                        { "id": "t1", "role": "Tool", "content": [
                            { "type": "tool_result", "tool_use_id": "missing",
                              "is_error": false, "output": "ORPHAN_OUT" }
                        ], "created_at": 1 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                } }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("ORPHAN_OUT"),
        "orphan result vanished: {text}"
    );
}

#[test]
fn transcript_marks_assistant_turn_once() {
    // The assistant turn is labelled once, on the message that opens
    // the response. Follow-on assistant messages after a tool
    // round-trip stay unlabelled, so `◀ assistant` isn't repeated.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 80, "height": 60 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [
                        { "id": "u1", "role": "User", "content": [
                            { "type": "text", "text": "do X" }
                        ], "created_at": 1 },
                        { "id": "a1", "role": "Assistant", "content": [
                            { "type": "tool_use", "id": "c1", "name": "shell",
                              "input": { "command": "cat a.rs" } }
                        ], "created_at": 2 },
                        { "id": "t1", "role": "Tool", "content": [
                            { "type": "tool_result", "tool_use_id": "c1",
                              "is_error": false, "output": "ok" }
                        ], "created_at": 3 },
                        { "id": "a2", "role": "Assistant", "content": [
                            { "type": "text", "text": "FINAL_ANSWER" }
                        ], "created_at": 4 }
                    ],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                } }
            }),
        )
        .expect("panel render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("FINAL_ANSWER"),
        "follow-on content missing: {text}"
    );
    assert!(text.contains("cat a.rs"), "call missing: {text}");
    // Assistant output is attributed per-block, not by a turn header: the
    // prose block carries a ● bullet, the tool card its own status glyph.
    assert!(
        !text.contains("◀ assistant"),
        "turn headers are replaced by per-block bullets: {text}"
    );
    assert!(
        text.lines().any(|l| l.trim().starts_with("● FINAL_ANSWER")),
        "assistant prose must carry a ● bullet: {text}"
    );
    assert!(
        text.lines().any(|l| l.trim().starts_with("\u{276f} do X")),
        "user prompt must carry the \u{276f} band prefix: {text}"
    );

    // The user row must carry the full-width band background style.
    fn find_user_row(node: &RenderNode) -> Option<&crate::render_tree::LineNode> {
        match node {
            RenderNode::Line(l) => {
                let joined: String = l.spans.iter().map(|s| s.text.as_str()).collect();
                joined.contains("do X").then_some(l)
            }
            RenderNode::Card(c) => c.children.iter().find_map(find_user_row),
            RenderNode::VStack(s) | RenderNode::HStack(s) => {
                s.children.iter().find_map(find_user_row)
            }
            _ => None,
        }
    }
    let user_row = find_user_row(&node).expect("user row present");
    assert_eq!(
        user_row.style.as_deref(),
        Some("ui.transcript.user.band"),
        "user rows must be band-tinted"
    );
}

fn line_styles(node: &RenderNode, needle: &str) -> Option<Vec<String>> {
    match node {
        RenderNode::Line(line) => {
            let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
            text.contains(needle)
                .then(|| line.spans.iter().filter_map(|s| s.style.clone()).collect())
        }
        RenderNode::Card(card) => card.children.iter().find_map(|n| line_styles(n, needle)),
        RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
            stack.children.iter().find_map(|n| line_styles(n, needle))
        }
        _ => None,
    }
}

#[test]
fn transcript_styles_lightweight_markdown_without_eating_malformed_input() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 36, "height": 30 },
                "scroll_offset": 0,
                "mode": "normal",
                "state": { "transcript": {
                    "messages": [{
                        "id": "a1", "role": "Assistant", "created_at": 1,
                        "content": [{ "type": "text", "text":
                            "### Styled heading\nUse `cargo test` now.\n```rust\nfn main() { // note\n    println!(\\\"hello\\\");\n}\n```\nunclosed `tick"
                        }]
                    }],
                    "streaming": { "text": "", "thinking": "", "tool_uses": [], "waiting": false }
                }}
            }),
        )
        .expect("panel render ok");

    let heading_styles = line_styles(&node, "Styled heading").unwrap();
    assert!(
        heading_styles.contains(&"markdown.heading.3".into()),
        "heading styles: {heading_styles:?}; tree: {node:#?}"
    );
    assert!(
        line_styles(&node, "cargo test")
            .unwrap()
            .iter()
            .any(|s| s.contains("markdown.code.inline"))
    );
    let code_styles = line_styles(&node, "fn main").unwrap();
    assert!(
        code_styles.iter().any(|s| s.contains("syntax.keyword")),
        "{code_styles:?}"
    );
    assert!(
        code_styles.iter().any(|s| s.contains("syntax.comment")),
        "{code_styles:?}"
    );
    let text = collect_text(&node);
    assert!(
        !text.contains("```"),
        "fence markers should be presentation syntax: {text}"
    );
    assert!(
        text.contains("unclosed `tick"),
        "malformed inline code must remain readable: {text}"
    );
}

#[test]
fn tool_use_header_keeps_distinct_span_styles() {
    // The header glyph, tool name, and argument summary must each
    // keep their own style; the panel's span-aware wrap must not
    // collapse them into a single color.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let node = host
        .call_renderer(
            "renderer.content.tool_use.render",
            serde_json::json!({
                "name": "bash",
                "status": "ok",
                "input": { "command": "ls -la" }
            }),
            serde_json::json!({}),
        )
        .expect("tool_use render ok");

    // Collect the first Line node's spans (style, text).
    fn first_line(node: &RenderNode) -> Option<Vec<(String, String)>> {
        match node {
            RenderNode::Line(l) => Some(
                l.spans
                    .iter()
                    .map(|s| (s.style.clone().unwrap_or_default(), s.text.clone()))
                    .collect(),
            ),
            RenderNode::Card(c) => c.children.iter().find_map(first_line),
            RenderNode::VStack(s) | RenderNode::HStack(s) => s.children.iter().find_map(first_line),
            _ => None,
        }
    }

    let spans = first_line(&node).expect("header line present");
    let styles: Vec<&str> = spans.iter().map(|(s, _)| s.as_str()).collect();
    assert!(
        styles.contains(&"ui.tool.glyph.pending"),
        "glyph style missing: {styles:?}"
    );
    assert!(
        styles.contains(&"ui.tool.label"),
        "name style missing: {styles:?}"
    );
    assert!(
        styles.contains(&"ui.tool.cmd"),
        "command style missing: {styles:?}"
    );
    let joined: String = spans.iter().map(|(_, t)| t.as_str()).collect();
    assert!(joined.contains("Bash"), "tool name missing: {joined}");
    assert!(joined.contains("ls -la"), "arg summary missing: {joined}");
}

/// The transcript panel rendered for `state` in a panel `width` by `height`.
fn transcript_text(state: serde_json::Value, width: u16, height: u16) -> String {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    transcript_text_on(&host, state, width, height)
}

/// The same on a host the caller has already configured.
fn transcript_text_on(
    host: &UiLuaHost,
    state: serde_json::Value,
    width: u16,
    height: u16,
) -> String {
    let node = host
        .call_panel_render(
            &transcript_renderer_id(host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": width, "height": height },
                "scroll_offset": 0,
                "mode": "insert",
                "state": state,
            }),
        )
        .expect("panel render ok");
    collect_text(&node)
}

#[test]
fn the_first_screen_names_where_you_are_and_the_keys_that_matter() {
    let state = serde_json::json!({
        "model": { "current": "glm-4.7" },
        "provider": { "current": "zai-coding" },
        "working_dir": "/work/rustbucket",
        "permission": { "current_mode": "regular" },
        "transcript": { "messages": [], "streaming": {} },
    });
    let text = transcript_text(state.clone(), 100, 30);
    for want in [
        "rustbucket",
        "glm-4.7 \u{b7} zai-coding \u{b7} /work/rustbucket",
        "Ask for a change, a fix or an explanation.",
        "ask first. /mode changes that.",
        "enter",
        "shift-enter",
        "ctrl-p",
        "ctrl-c",
        "/help",
        "all commands",
    ] {
        assert!(text.contains(want), "missing {want:?} in\n{text}");
    }
    // A mode that asks nothing says so.
    let mut allow = state.clone();
    allow["permission"]["current_mode"] = "dangerous".into();
    assert!(transcript_text(allow, 100, 30).contains("nothing asks first"));
}

#[test]
fn the_first_screen_fits_every_common_size() {
    use unicode_width::UnicodeWidthStr;
    let state = serde_json::json!({
        "model": { "current": "glm-4.7" },
        "provider": { "current": "zai-coding" },
        "working_dir": "/work/rustbucket",
        "permission": { "current_mode": "regular" },
        "transcript": { "messages": [], "streaming": {} },
    });
    // The panel is the screen less the status line and the input box.
    for (width, height) in [(80u16, 16u16), (120, 32), (200, 52), (60, 12)] {
        let text = transcript_text(state.clone(), width, height);
        let rows: Vec<&str> = text.lines().collect();
        assert!(
            rows.len() <= usize::from(height),
            "{width}x{height}: {} rows\n{text}",
            rows.len()
        );
        for row in &rows {
            assert!(
                UnicodeWidthStr::width(*row) <= usize::from(width),
                "{width}x{height}: a row is wider than the panel: {row:?}"
            );
        }
        assert!(text.contains("enter") && text.contains("/help"), "{text}");
    }
    // Two columns where they fit, one where they do not.
    let wide = transcript_text(state.clone(), 100, 30);
    assert!(
        wide.lines()
            .any(|l| l.contains("enter") && l.contains("shift-enter")),
        "{wide}"
    );
    let narrow = transcript_text(state, 60, 30);
    assert!(
        !narrow
            .lines()
            .any(|l| l.contains("send") && l.contains("shift-enter")),
        "{narrow}"
    );
}

/// A cwd longer than the panel is cut from its left with an ellipsis, so the
/// folders that name the project stay.
#[test]
fn a_long_directory_on_the_first_screen_is_cut_from_the_left() {
    use unicode_width::UnicodeWidthStr;
    let cwd = "/tmp/project/workspaces/checkouts/long-folder-name/scratch/review/rev2";
    let state = serde_json::json!({
        "model": { "current": "fake-1" },
        "provider": { "current": "fake" },
        "working_dir": cwd,
        "permission": { "current_mode": "regular" },
        "transcript": { "messages": [], "streaming": {} },
    });
    for width in [40u16, 60, 80] {
        let text = transcript_text(state.clone(), width, 30);
        let row = text
            .lines()
            .find(|l| l.contains("fake-1"))
            .unwrap_or_else(|| panic!("{width}: no whereabouts row in\n{text}"));
        assert!(
            UnicodeWidthStr::width(row) < usize::from(width),
            "{width}: {row:?} does not fit"
        );
        assert!(
            row.contains("\u{2026}"),
            "{width}: nothing marks the cut: {row:?}"
        );
        assert!(row.trim_end().ends_with("rev2"), "{width}: {row:?}");
    }
    // Room enough: the path stays whole.
    let wide = transcript_text(state, 120, 30);
    assert!(wide.contains(cwd), "{wide}");
}

/// The first screen names the keys the keymap has, not the ones it shipped
/// with: a rebind shows, and a key the user removed is not advertised.
#[test]
fn the_first_screen_follows_the_keymap() {
    let state = serde_json::json!({
        "model": { "current": "glm-4.7" },
        "provider": { "current": "zai-coding" },
        "working_dir": "/work/rustbucket",
        "permission": { "current_mode": "regular" },
        "transcript": { "messages": [], "streaming": {} },
    });
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let before = transcript_text_on(&host, state.clone(), 100, 30);
    assert!(
        before.contains("ctrl-p") && before.contains("command palette"),
        "{before}"
    );
    assert!(before.contains("stop a turn"), "{before}");

    // The user's rebind outranks the bundled keys it changes.
    let _window = host.vm.open_registration(rb_lua::Owner::User);
    host.vm
        .with_root(
            rb_lua::Root::new(rb_lua::Owner::User, "user:init.lua"),
            || {
                host.lua
                    .load(
                        r#"
                        rb.ui.keymap.unset("insert", "<C-p>")
                        rb.ui.keymap.set("insert", "<C-k>", "command_palette")
                        rb.ui.keymap.unset("insert", "<C-c>")
                    "#,
                    )
                    .exec()
            },
        )
        .expect("rebind ok");
    let after = transcript_text_on(&host, state, 100, 30);
    assert!(after.contains("ctrl-k"), "{after}");
    assert!(!after.contains("ctrl-p"), "{after}");
    assert!(
        !after.contains("stop a turn"),
        "an unbound key is not advertised:\n{after}"
    );
    assert!(after.contains("command palette"), "{after}");
}

#[test]
fn a_renamed_approval_action_is_an_error_that_names_the_new_one() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let err = host
        .lua
        .load(r#"rb.ui.keymap.set("approval", "a", "approval.menu_select")"#)
        .exec()
        .expect_err("the old name is refused");
    assert!(
        err.to_string()
            .contains("approval.menu_select is now approval.respond"),
        "{err}"
    );
    host.lua
        .load(r#"rb.ui.keymap.set("approval", "a", "approval.respond_always")"#)
        .exec()
        .expect("the new name binds");
}

#[test]
fn keymap_lookup_names_the_keys_bound_to_an_action() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let keys: Vec<String> = host
        .lua
        .load(r#"return rb.ui.keymap.lookup("insert", "input.insert_newline")"#)
        .eval()
        .expect("lookup ok");
    assert_eq!(keys, ["shift-enter", "ctrl-j"]);
    let none: Vec<String> = host
        .lua
        .load(r#"return rb.ui.keymap.lookup("normal", "command_palette")"#)
        .eval()
        .expect("lookup ok");
    assert!(none.is_empty(), "{none:?}");
}

#[test]
fn a_notice_is_told_from_the_model_and_an_error_from_a_notice() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let node = host
        .call_panel_render(
            &transcript_renderer_id(&host),
            serde_json::json!({
                "panel_id": "transcript",
                "area": { "width": 40, "height": 20 },
                "scroll_offset": 0,
                "mode": "insert",
                "state": { "transcript": { "streaming": {}, "messages": [
                    { "id": "1", "role": "System", "content": "error: the provider said no" },
                    { "id": "3", "role": "system", "content": [
                        { "type": "text", "text": "plugin warning: test.lua" }
                    ] },
                    { "id": "4", "role": "system", "content": [
                        { "type": "text", "text": "← researcher succeeded" }
                    ] },
                    { "id": "2", "role": "System", "content":
                        "agents:\n  explore \u{2014} Read-only codebase exploration and a long tail" },
                ] } },
            }),
        )
        .expect("panel render ok");
    let text = collect_text(&node);
    for (line, style) in [
        ("✗ error: the provider said no", "command.err"),
        ("! plugin warning: test.lua", "command.warn"),
        ("• agents:", "command.key"),
        ("← researcher succeeded", "command.key"),
    ] {
        let styles = line_styles(&node, line).unwrap_or_else(|| panic!("missing {line}: {text}"));
        assert!(styles.iter().any(|s| s == style), "{line}: {styles:?}");
    }
    assert!(!text.contains("• ←"), "{text}");
    // An entry of the list wraps under its own text, not at the edge.
    let wrapped: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.contains("explore"))
        .skip(1)
        .collect();
    assert!(
        wrapped
            .iter()
            .any(|l| l.starts_with("    ") && !l.trim().is_empty()),
        "the wrapped part of a list entry hangs under it:\n{text}"
    );
}

#[test]
fn a_queued_command_says_so_and_a_queued_message_does_not() {
    let queued = |command: bool| {
        transcript_text(
            serde_json::json!({
                "transcript": {
                    "messages": [{ "id": "1", "role": "User", "content": "go" }],
                    "streaming": { "waiting": true },
                    "queued_messages": [{ "text": "/compact", "index": 0, "command": command }],
                },
            }),
            80,
            20,
        )
    };
    let command = queued(true);
    assert!(
        command.contains("queued command, runs when the turn ends"),
        "{command}"
    );
    assert!(command.contains("/compact"), "{command}");
    let message = queued(false);
    assert!(message.contains("queued"), "{message}");
    assert!(!message.contains("runs when the turn ends"), "{message}");
}

#[test]
fn a_waiting_message_says_how_it_will_be_delivered() {
    let card = |delivery: &str| {
        transcript_text(
            serde_json::json!({
                "transcript": {
                    "messages": [{ "id": "1", "role": "User", "content": "go" }],
                    "streaming": { "waiting": true },
                    "queued_messages": [
                        { "text": "use tabs", "index": 0, "delivery": delivery }
                    ],
                },
            }),
            80,
            20,
        )
    };
    let steer = card("steer");
    assert!(
        steer.contains("steering, joins the turn at its next step"),
        "{steer}"
    );
    assert!(steer.contains("use tabs"), "{steer}");
    let queue = card("queue");
    assert!(queue.contains("queued, sent when the turn ends"), "{queue}");
    let interrupt = card("interrupt");
    assert!(
        interrupt.contains("interrupting, sent as soon as the turn stops"),
        "{interrupt}"
    );
}

#[test]
fn the_input_footer_is_empty_idle_and_names_the_keys_that_steer_and_stop_during_a_turn() {
    let footer = |streaming: bool, waiting: usize| {
        let host = make_host_untimed();
        host.load_stdlib().expect("load stdlib ok");
        let mut ctx = base_ctx(&[]);
        if streaming {
            ctx["waiting_ms"] = serde_json::json!(10);
        }
        ctx["state"]["transcript"]["queued_messages"] = serde_json::json!(
            (0..waiting)
                .map(|i| serde_json::json!({ "text": "x", "index": i }))
                .collect::<Vec<_>>()
        );
        let node = host
            .call_panel_render(&input_renderer_id(&host), ctx)
            .expect("panel render ok");
        format!("{node:?}")
    };
    // Idle, the box carries no key hints and its border is the muted one.
    let idle = footer(false, 0);
    assert!(!idle.contains("enter sends"), "{idle}");
    assert!(!idle.contains("steers"), "{idle}");
    assert!(
        idle.contains("style: Some(\"ui.input.border+ui.input.border.idle\")"),
        "{idle}"
    );
    let busy = footer(true, 0);
    assert!(busy.contains("enter steers"), "{busy}");
    assert!(busy.contains("esc stops"), "{busy}");
    assert!(
        busy.contains("style: Some(\"ui.input.border+ui.input.border.busy\")"),
        "{busy}"
    );
    let pending = footer(true, 1);
    assert!(pending.contains("esc takes back"), "{pending}");
}

fn collect_text(node: &RenderNode) -> String {
    fn walk(node: &RenderNode, out: &mut String) {
        match node {
            RenderNode::Text(text) => {
                out.push_str(&text.text);
                out.push('\n');
            }
            // A picker node paints live picker state, not text of its own.
            RenderNode::PickerQuery(_)
            | RenderNode::PickerList(_)
            | RenderNode::PickerPreview(_) => {}
            RenderNode::Line(line) => {
                for span in &line.spans {
                    out.push_str(&span.text);
                }
                out.push('\n');
            }
            RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
                for child in &stack.children {
                    walk(child, out);
                }
            }
            RenderNode::Card(card) => {
                if let Some(title) = &card.title {
                    out.push_str(title);
                    out.push('\n');
                }
                for child in &card.children {
                    walk(child, out);
                }
            }
            RenderNode::List(list) => {
                for item in &list.items {
                    walk(item, out);
                }
            }
            RenderNode::Table(table) => {
                for cell in &table.headers {
                    out.push_str(&cell.text);
                }
                out.push('\n');
                for row in &table.rows {
                    for cell in row {
                        out.push_str(&cell.text);
                    }
                    out.push('\n');
                }
            }
            RenderNode::Tree(tree) => {
                out.push_str(&tree.label.text);
                out.push('\n');
                for child in &tree.children {
                    out.push_str(&child.label.text);
                    out.push('\n');
                }
            }
            RenderNode::Json(json) => {
                out.push_str(&json.value.to_string());
                out.push('\n');
            }
            RenderNode::Gauge(gauge) => {
                out.push_str(&gauge.label);
                out.push('\n');
            }
            RenderNode::Float(float) => {
                walk(&float.child, out);
            }
            RenderNode::Scroll(scroll) => walk(&scroll.child, out),
            RenderNode::Tagged(tagged) => walk(&tagged.child, out),
            RenderNode::Link(link) => {
                out.push_str(&link.text);
                out.push('\n');
            }
            RenderNode::Input(input) => {
                out.push_str(input.default.as_deref().unwrap_or_default());
                out.push('\n');
            }
            RenderNode::Spacer(_) => {}
        }
    }

    let mut out = String::new();
    walk(node, &mut out);
    out
}

fn max_spacer_height(node: &RenderNode) -> u16 {
    fn walk(node: &RenderNode, max_height: &mut u16) {
        match node {
            RenderNode::Spacer(spacer) => {
                *max_height = (*max_height).max(spacer.height);
            }
            RenderNode::VStack(stack) | RenderNode::HStack(stack) => {
                for child in &stack.children {
                    walk(child, max_height);
                }
            }
            RenderNode::Card(card) => {
                for child in &card.children {
                    walk(child, max_height);
                }
            }
            RenderNode::List(list) => {
                for item in &list.items {
                    walk(item, max_height);
                }
            }
            _ => {}
        }
    }

    let mut max_height = 0;
    walk(node, &mut max_height);
    max_height
}

#[test]
fn action_from_string_maps_dictation_toggle() {
    assert!(matches!(
        action_from_string("dictation.toggle"),
        UiAction::ToggleDictation
    ));
    assert!(matches!(
        action_from_string("dictation_toggle"),
        UiAction::ToggleDictation
    ));
}

#[test]
fn rb_dictation_setup_parses_config_into_registry() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    host.lua
        .load(
            r#"
            rb.dictation.setup({
              enabled = true,
              mode = "toggle",
              stt = {
                engine = "command",
                command = { "my-stt.sh" },
                whisper_cpp = { language = "en", prompt = "hint text" },
              },
              capture = { device = "alsa_input.pci", sample_rate = 8000 },
              refine = {
                enabled = true, engine = "command",
                command = { "my-clean.sh" },
              },
            })
        "#,
        )
        .exec()
        .expect("setup ok");

    let eff = host.registries.dictation.lock().unwrap().effective();
    assert!(eff.enabled);
    assert_eq!(eff.stt.engine, "command");
    assert_eq!(
        eff.stt.command.clone().unwrap_or_default(),
        vec!["my-stt.sh".to_string()]
    );
    assert_eq!(eff.stt.whisper_cpp.language, "en");
    assert_eq!(eff.capture.device, "alsa_input.pci");
    assert_eq!(eff.capture.sample_rate, 8000);
    assert_eq!(eff.refine.engine, "command");
    assert_eq!(
        eff.refine.command.clone().unwrap_or_default(),
        vec!["my-clean.sh".to_string()]
    );
    // Inline string prompt parsed as Inline (not Function/File).
    assert!(matches!(
        eff.stt.whisper_cpp.prompt,
        crate::dictation::config::PromptSpec::Inline(ref s) if s == "hint text"
    ));
}

#[test]
fn rb_dictation_setup_rejects_unknown_engine() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    let res = host
        .lua
        .load(r#"rb.dictation.setup({ stt = { engine = "bogus" } })"#)
        .exec();
    assert!(
        res.is_err(),
        "unknown stt engine must error loudly, not silently misbehave"
    );
}

#[test]
fn rb_dictation_setup_function_prompt_resolves_via_callback() {
    // A Lua function prompt is stored as a callback and resolved on the
    // host thread at record time — the seam that lets prompts be dynamic.
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    host.lua
        .load(
            r#"
            rb.dictation.setup({
              stt = {
                whisper_cpp = {
                  prompt = function(ctx) return "dynamic-" .. (ctx.language or "?") end,
                },
              },
            })
        "#,
        )
        .exec()
        .expect("setup ok");

    let eff = host.registries.dictation.lock().unwrap().effective();
    let ctx = serde_json::json!({ "language": "en" });
    let resolved = eff
        .stt
        .whisper_cpp
        .prompt
        .resolve(|id| host.call_string_callback(id, ctx.clone()))
        .expect("resolve ok");
    assert_eq!(resolved.as_deref(), Some("dynamic-en"));
}

#[test]
fn stdlib_registers_dictation_keymap_and_segment() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");
    // The default toggle keymap and statusline segment ship from stdlib.
    assert!(
        host.registries
            .statusline
            .lock()
            .unwrap()
            .get_segment("dictation")
            .is_some(),
        "dictation statusline segment must be registered"
    );
}

// ---------------------------------------------------------------------------
// Deadline pre-emption (issue #57)
// ---------------------------------------------------------------------------

/// A panel renderer stuck in an infinite loop must be pre-empted by the
/// instruction-count deadline hook and surface as `Err`, rather than hanging
/// the caller forever. The work runs on a spawned thread guarded by an outer
/// `recv_timeout`, so a regression (hook not firing) fails the test instead of
/// wedging the whole suite.
#[test]
fn runaway_panel_render_is_preempted() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        // Small-but-nonzero panel budget: long enough to prove the hook is
        // what stops the loop (not the pre-call boundary check), short enough
        // that the test finishes quickly.
        let host = make_host().with_budget(UiLuaBudget {
            panel_render_ms: 50,
            ..UiLuaBudget::default()
        });
        host.lua
            .load(
                r#"
                rb.ui.panel.register("runaway", {
                    render = function(_ctx)
                        while true do end
                    end,
                })
                "#,
            )
            .exec()
            .expect("register runaway panel");
        let result = host.call_panel_render(
            "panel.runaway.render",
            serde_json::json!({ "panel_id": "runaway" }),
        );
        let _ = tx.send(result.is_err());
    });

    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(is_err) => {
            handle.join().expect("render thread panicked");
            assert!(
                is_err,
                "runaway panel render must return Err once the deadline passes"
            );
        }
        Err(_) => panic!("runaway panel render was not pre-empted within 10s (hook not firing)"),
    }
}

/// A cheap renderer that finishes well inside its budget must be unaffected by
/// the deadline hook: it returns `Ok` with its output intact.
#[test]
fn fast_panel_render_is_unaffected_by_deadline_hook() {
    let host = make_host();
    host.lua
        .load(
            r#"
            rb.ui.panel.register("fast", {
                render = function(_ctx)
                    return "hello from fast renderer"
                end,
            })
            "#,
        )
        .exec()
        .expect("register fast panel");

    let node = host
        .call_panel_render(
            "panel.fast.render",
            serde_json::json!({ "panel_id": "fast" }),
        )
        .expect("fast render ok");

    let text = collect_text(&node);
    assert!(
        text.contains("hello from fast renderer"),
        "fast renderer output must survive the deadline hook: {text}"
    );
}

#[test]
fn rb_ui_layout_activate_selects_registered_layout() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    host.lua
        .load(
            r#"
                rb.ui.layout.register("alt", {
                  root = {
                    direction = "vertical",
                    children = { { panel = "transcript", grow = 1 } },
                  },
                })
                rb.ui.layout.activate("alt")
            "#,
        )
        .exec()
        .expect("register + activate ok");

    assert_eq!(host.registries.layouts.lock().unwrap().active(), "alt");
}

#[test]
fn rb_ui_layout_activate_unknown_errors() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    let err = host
        .lua
        .load(r#"rb.ui.layout.activate("does-not-exist")"#)
        .exec();
    assert!(err.is_err(), "activating an unknown layout must error");
    // The default active layout is untouched.
    assert_eq!(host.registries.layouts.lock().unwrap().active(), "default");
}

#[test]
fn layout_predicates_materialize_snapshot_only_when_the_function_can_read_it() {
    let host = make_host();
    host.load_stdlib().unwrap();
    host.lua
        .globals()
        .set(
            "native_predicate",
            host.lua
                .create_function(|_, state: Table| Ok(state.get::<u64>("marker")? == 7))
                .unwrap(),
        )
        .unwrap();
    host.lua
        .load(
            r##"
        predicate_enabled = true
        predicate_calls = 0
        rb.ui.layout.register("arguments", {
            root = { direction = "vertical", children = {
                { panel = "none", height = 1, when = function()
                    predicate_calls = predicate_calls + 1
                    return predicate_enabled
                end },
                { panel = "fixed", height = 1, when = function(state)
                    return state.marker == 7
                end },
                { panel = "variadic", height = 1, when = function(...)
                    return select("#", ...) == 1 and (...).marker == 7
                end },
                { panel = "native", height = 1, when = native_predicate },
            } }
        })
    "##,
        )
        .exec()
        .unwrap();
    let callbacks = host
        .registries
        .layouts
        .lock()
        .unwrap()
        .when_callbacks("arguments");
    for (panel, callback) in &callbacks {
        let serialized = std::cell::Cell::new(0);
        assert!(
            host.call_layout_predicate_with(callback, || {
                serialized.set(serialized.get() + 1);
                json_to_lua_value(&host.lua, &serde_json::json!({"marker": 7}))
            })
            .unwrap()
        );
        assert_eq!(serialized.get(), usize::from(panel != "none"), "{panel}");
    }
    host.lua.globals().set("predicate_enabled", false).unwrap();
    let (_, callback) = callbacks.iter().find(|(panel, _)| panel == "none").unwrap();
    assert!(
        !host
            .call_layout_predicate_with(callback, || panic!("unused snapshot built"))
            .unwrap()
    );
    assert_eq!(host.lua.globals().get::<u64>("predicate_calls").unwrap(), 2);
}

#[test]
fn layout_predicates_that_read_state_still_get_private_current_snapshots() {
    let host = make_host();
    host.load_stdlib().unwrap();
    host.lua
        .load(
            r#"
        rb.ui.layout.register("private-state", {
            root = { direction = "vertical", children = {
                { panel = "mutate", height = 1, when = function(state)
                    state.transcript.messages[1].content[1].text = "modified"
                    return true
                end },
                { panel = "read", height = 1, when = function(state)
                    return state.transcript.messages[1].content[1].text == expected
                end },
            } }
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
        .when_callbacks("private-state");
    let mut snapshot = TuiSnapshot::default();
    for text in ["first", "second"] {
        snapshot.transcript.messages = vec![rb_ipc::TranscriptMessage::user_text(text)];
        host.lua.globals().set("expected", text).unwrap();
        for panel in ["mutate", "read", "read"] {
            let (_, callback) = callbacks.iter().find(|(id, _)| id == panel).unwrap();
            assert!(host.call_layout_predicate(callback, &snapshot).unwrap());
        }
        assert_eq!(
            snapshot.transcript.messages[0].content,
            vec![rb_ipc::ContentBlock::Text { text: text.into() }]
        );
    }
}

#[test]
fn layout_when_predicates_evaluate_true_false_and_error() {
    let host = make_host();
    host.load_stdlib().expect("load_stdlib ok");

    host.lua
        .load(
            r#"
                rb.ui.layout.register("gated", {
                  root = {
                    direction = "vertical",
                    children = {
                      { panel = "transcript", grow = 1 },
                      { panel = "shown",   height = 3, when = function(_) return true end },
                      { panel = "hidden",  height = 3, when = function(_) return false end },
                      { panel = "broken",  height = 3, when = function(_) error("boom") end },
                    },
                  },
                })
            "#,
        )
        .exec()
        .expect("register gated layout ok");

    let pairs = host
        .registries
        .layouts
        .lock()
        .unwrap()
        .when_callbacks("gated");
    let cb = |panel: &str| -> String {
        pairs
            .iter()
            .find(|(p, _)| p == panel)
            .map(|(_, c)| c.clone())
            .unwrap_or_else(|| panic!("no when-callback for panel {panel}"))
    };
    let snap = TuiSnapshot::default();

    assert!(host.call_layout_predicate(&cb("shown"), &snap).unwrap());
    assert!(!host.call_layout_predicate(&cb("hidden"), &snap).unwrap());
    // An erroring predicate surfaces as Err, which the runtime treats as
    // fail-open (panel stays visible).
    assert!(host.call_layout_predicate(&cb("broken"), &snap).is_err());
}

#[test]
fn float_render_node_parses_from_panel_table() {
    use crate::render_tree::{FloatAnchor, FloatDim};

    let host = make_host();
    let rendered: Value = host
        .lua
        .load(
            r#"
                return {
                    kind = "float",
                    anchor = "top_right",
                    x = 2,
                    y = -1,
                    width = "60%",
                    height = 12,
                    z = 42,
                    clear = true,
                    style = "ui.autocomplete.border",
                    child = {
                        kind = "card",
                        title = "Popup",
                        border = "rounded",
                        children = { { kind = "text", text = "hi" } },
                    },
                }
            "#,
        )
        .eval()
        .expect("float render ok");

    let node = render_node_from_lua_value(rendered).expect("render node ok");
    match node {
        RenderNode::Float(f) => {
            assert_eq!(f.anchor, FloatAnchor::TopRight);
            assert_eq!(f.x, 2);
            assert_eq!(f.y, -1);
            assert_eq!(f.width, FloatDim::Percent(60));
            assert_eq!(f.height, FloatDim::Cells(12));
            assert_eq!(f.z, 42);
            assert!(f.clear);
            assert_eq!(f.style.as_deref(), Some("ui.autocomplete.border"));
            assert!(matches!(*f.child, RenderNode::Card(_)));
        }
        other => panic!("expected float node, got {other:?}"),
    }
}

#[test]
fn float_render_node_defaults_apply() {
    use crate::render_tree::{FloatAnchor, FloatDim};

    let host = make_host();
    let rendered: Value = host
        .lua
        .load(
            r#"
                return {
                    kind = "float",
                    child = { kind = "text", text = "x" },
                }
            "#,
        )
        .eval()
        .expect("float render ok");

    let node = render_node_from_lua_value(rendered).expect("render node ok");
    match node {
        RenderNode::Float(f) => {
            assert_eq!(f.anchor, FloatAnchor::Center);
            assert_eq!(f.x, 0);
            assert_eq!(f.y, 0);
            assert_eq!(f.width, FloatDim::Percent(50));
            assert_eq!(f.height, FloatDim::Percent(50));
            assert_eq!(f.z, 0);
            assert!(f.clear, "clear defaults to true");
        }
        other => panic!("expected float node, got {other:?}"),
    }
}

#[test]
fn float_render_node_requires_child() {
    let host = make_host();
    let rendered: Value = host
        .lua
        .load(r#"return { kind = "float" }"#)
        .eval()
        .expect("eval ok");
    let err = render_node_from_lua_value(rendered).unwrap_err();
    assert!(
        err.to_string().contains("child"),
        "error should mention the missing child: {err}"
    );
}

#[test]
fn lua_key_notation_spells_a_capital_three_ways_as_one_chord() {
    let chord = |key: &str, shift: bool| KeyChord {
        key: key.to_string(),
        ctrl: false,
        alt: false,
        shift,
    };
    let want = KeySequence(vec![chord("g", true)]);
    for spelling in ["G", "<S-g>", "<S-G>"] {
        assert_eq!(parse_lua_key(spelling).unwrap(), want, "{spelling}");
    }
    // Plain `g` stays a different chord, and a sequence mixes both.
    assert_eq!(
        parse_lua_key("g").unwrap(),
        KeySequence(vec![chord("g", false)])
    );
    assert_eq!(
        parse_lua_key("gG").unwrap(),
        KeySequence(vec![chord("g", false), chord("g", true)])
    );
}

#[test]
fn lua_key_notation_shifted_symbol_is_the_symbol() {
    let want = KeySequence(vec![KeyChord {
        key: "!".to_string(),
        ctrl: false,
        alt: false,
        shift: false,
    }]);
    assert_eq!(parse_lua_key("!").unwrap(), want);
    assert_eq!(parse_lua_key("<S-1>").unwrap(), want);
}

#[test]
fn lua_key_notation_keeps_modifiers_on_a_capital() {
    let chord = parse_lua_key("<C-S-y>").unwrap().0.remove(0);
    assert_eq!(chord.key, "y");
    assert!(chord.ctrl && chord.shift && !chord.alt);
}

// Regression: `show_help` and the other UI names in the built-in
// table parsed as Lua callbacks nobody registered, so binding them did
// nothing. Every name the table lists must become a real action.
#[test]
fn every_builtin_action_parses_to_an_action_of_its_own() {
    for name in BUILTIN_ACTIONS {
        assert!(
            !matches!(action_from_string(name), UiAction::LuaCallback { .. }),
            "{name} falls through to a Lua callback"
        );
    }
}

#[test]
fn an_action_that_starts_with_a_slash_is_a_command_line() {
    match action_from_string("/theme dark") {
        UiAction::Command { line } => assert_eq!(line, "/theme dark"),
        other => panic!("expected a command, got {other:?}"),
    }
}

fn run_as_plugin(host: &UiLuaHost, plugin: &str, source: &str) {
    host.lua
        .load(source)
        .set_name(rb_lua::attribution::chunk::bundled(plugin, "ui.lua"))
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

#[test]
fn layout_active_and_list_name_the_layouts_with_their_owners() {
    let host = make_host();
    host.lua
        .load(r#"rb.ui.panel.register("p", { render = function() return "p" end })"#)
        .exec()
        .unwrap();
    run_as_plugin(
        &host,
        "owned",
        r#"rb.ui.layout.register("mine", { root = { direction = "vertical", children = { { panel = "p", grow = 1 } } } })"#,
    );
    let rows: Vec<String> = host
        .lua
        .load(
            r#"
            local rows = {}
            for _, row in ipairs(rb.ui.layout.list()) do rows[#rows + 1] = row.id .. "|" .. row.owner end
            return rows
            "#,
        )
        .eval::<Vec<String>>()
        .unwrap();
    assert_eq!(rows, ["mine|plugin:owned"]);
    let active: String = host
        .lua
        .load("return rb.ui.layout.active()")
        .eval()
        .unwrap();
    assert_eq!(active, "default");
    host.lua
        .load(r#"rb.ui.layout.activate("mine")"#)
        .exec()
        .unwrap();
    let active: String = host
        .lua
        .load("return rb.ui.layout.active()")
        .eval()
        .unwrap();
    assert_eq!(active, "mine");
}

#[test]
fn panel_list_names_the_owner_and_who_replaced_it() {
    let host = make_host();
    run_as_plugin(
        &host,
        "first",
        r#"
        rb.ui.panel.register("a", { render = function() return "a" end })
        rb.ui.panel.register("b", { render = function() return "b" end })
        "#,
    );
    run_as_plugin(
        &host,
        "second",
        r#"rb.ui.panel.replace("a", { render = function() return "a2" end })"#,
    );
    // The owner who replaces its own panel does not count as a replacement.
    run_as_plugin(
        &host,
        "first",
        r#"rb.ui.panel.replace("b", { render = function() return "b2" end })"#,
    );
    let rows: Vec<String> = host
        .lua
        .load(
            r#"
            local rows = {}
            for _, row in ipairs(rb.ui.panel.list()) do
              rows[#rows + 1] = row.id .. "|" .. row.owner .. "|" .. (row.replaced_by or "-")
            end
            return rows
            "#,
        )
        .eval()
        .unwrap();
    assert_eq!(rows, ["a|plugin:first|plugin:second", "b|plugin:first|-"]);
}
