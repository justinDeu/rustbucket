//! The UI Lua additions of `ui-api`: one test for each function, and the
//! refusals that go with it.

use super::plugin_tests::{bundled, load_plan, scratch, session_plugin, write};
use super::*;
use serde_json::json;

fn host() -> UiLuaHost {
    let host = UiLuaHost::new().expect("host");
    host.load_stdlib().expect("stdlib");
    host
}

fn run(host: &UiLuaHost, source: &str) {
    host.lua
        .load(source)
        .exec()
        .unwrap_or_else(|e| panic!("{source}: {e}"));
}

fn fails(host: &UiLuaHost, source: &str) -> String {
    host.lua.load(source).exec().expect_err(source).to_string()
}

#[test]
fn renderer_revision_and_disabled_callbacks_are_consistent() {
    let host = host();
    run(
        &host,
        r#"
        local calls = 0
        local before = rb.ui.renderer.generation()
        rb.ui.renderer.register('content.revision_test', { render = function()
          calls = calls + 1
          return { kind = 'line', spans = {{ text = 'custom' }} }
        end })
        assert(rb.ui.renderer.generation() ~= before)
        rb.ui.renderer.render('revision_test', {}, {})
        assert(calls == 1)
        before = rb.ui.renderer.generation()
        rb.ui.renderer.disable('content.revision_test')
        assert(rb.ui.renderer.generation() ~= before)
        rb.ui.renderer.render('revision_test', {}, {})
        assert(calls == 1, 'disabled callbacks must not render cached presentation')
    "#,
    );
}

// --- rb.ui.statusline.insert -------------------------------------------------

fn group(host: &UiLuaHost, name: &str, which: StatuslineGroup) -> Vec<String> {
    host.registries
        .statusline
        .lock()
        .unwrap()
        .get_composition(name)
        .expect("composition")
        .group(which)
        .to_vec()
}

const THREE: &str = r#"
    for _, name in ipairs({ "one", "two", "three", "new" }) do
      rb.ui.statusline.segment(name, { render = function() return name end })
    end
    rb.ui.statusline.register("bar", { left = { "one", "two", "three" } })
"#;

#[test]
fn an_insert_goes_to_the_end_of_the_group_by_default() {
    let host = host();
    run(&host, THREE);
    run(&host, r#"rb.ui.statusline.insert("bar", "left", "new")"#);
    assert_eq!(
        group(&host, "bar", StatuslineGroup::Left),
        ["one", "two", "three", "new"]
    );
}

#[test]
fn an_insert_can_follow_or_precede_a_segment() {
    let host = host();
    run(&host, THREE);
    run(
        &host,
        r#"rb.ui.statusline.insert("bar", "left", "new", { after = "one" })"#,
    );
    assert_eq!(
        group(&host, "bar", StatuslineGroup::Left),
        ["one", "new", "two", "three"]
    );
    run(
        &host,
        r#"rb.ui.statusline.insert("bar", "left", "new", { before = "one" })"#,
    );
    assert_eq!(
        group(&host, "bar", StatuslineGroup::Left),
        ["new", "one", "two", "three"],
        "an inserted segment moves when it is inserted again"
    );
}

#[test]
fn an_insert_into_an_empty_group_fills_it() {
    let host = host();
    run(&host, THREE);
    run(&host, r#"rb.ui.statusline.insert("bar", "right", "new")"#);
    assert_eq!(group(&host, "bar", StatuslineGroup::Right), ["new"]);
}

#[test]
fn an_inserted_segment_draws_with_the_composition() {
    let host = host();
    run(&host, THREE);
    run(
        &host,
        r#"rb.ui.statusline.insert("bar", "left", "new", { after = "one" })"#,
    );
    let text: String = host
        .lua
        .load(r#"return rb.ui.statusline.render("bar", {}, 40)"#)
        .eval::<mlua::Table>()
        .map(|node| {
            let node = render_node_from_lua_value(mlua::Value::Table(node)).unwrap();
            match node {
                RenderNode::Line(line) => line.spans.iter().map(|s| s.text.as_str()).collect(),
                other => panic!("{other:?}"),
            }
        })
        .unwrap();
    let one = text.find("one").unwrap();
    let new = text.find("new").unwrap();
    let two = text.find("two").unwrap();
    assert!(one < new && new < two, "{text:?}");
}

#[test]
fn an_insert_is_refused_for_an_unknown_composition_group_or_both_anchors() {
    let host = host();
    run(&host, THREE);
    let err = fails(&host, r#"rb.ui.statusline.insert("nope", "left", "new")"#);
    assert!(
        err.contains("rb.ui.statusline.insert") && err.contains("nope"),
        "{err}"
    );
    let err = fails(&host, r#"rb.ui.statusline.insert("bar", "middle", "new")"#);
    assert!(err.contains("middle"), "{err}");
    let err = fails(
        &host,
        r#"rb.ui.statusline.insert("bar", "left", "new", { after = "one", before = "two" })"#,
    );
    assert!(err.contains("after") && err.contains("before"), "{err}");
}

#[test]
fn a_patch_that_replaces_the_group_drops_the_insert_and_it_is_reported() {
    let host = host();
    run(&host, THREE);
    run(&host, r#"rb.ui.statusline.insert("bar", "left", "new")"#);
    assert!(host.statusline_problems().is_empty());

    run(
        &host,
        r#"rb.ui.statusline.patch("bar", { left = { "one" } })"#,
    );
    let problems = host.statusline_problems();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].kind, StatuslineProblemKind::Dropped);
    assert_eq!(problems[0].segment, "new");
    assert!(problems[0].is_fatal());
    assert!(
        problems[0].message().contains("'new'"),
        "{}",
        problems[0].message()
    );
}

#[test]
fn a_patch_of_another_group_keeps_the_insert() {
    let host = host();
    run(&host, THREE);
    run(&host, r#"rb.ui.statusline.insert("bar", "left", "new")"#);
    run(
        &host,
        r#"rb.ui.statusline.patch("bar", { right = { "one" } })"#,
    );
    assert!(host.statusline_problems().is_empty());
}

#[test]
fn an_insert_of_a_segment_nobody_registered_is_reported() {
    let host = host();
    run(&host, THREE);
    run(&host, r#"rb.ui.statusline.insert("bar", "left", "ghost")"#);
    let problems = host.statusline_problems();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].kind, StatuslineProblemKind::UnknownSegment);
}

#[test]
fn an_anchor_that_is_not_there_puts_the_segment_last_and_says_so() {
    let host = host();
    run(&host, THREE);
    run(
        &host,
        r#"rb.ui.statusline.insert("bar", "left", "new", { after = "gone" })"#,
    );
    assert_eq!(
        group(&host, "bar", StatuslineGroup::Left),
        ["one", "two", "three", "new"]
    );
    let problems = host.statusline_problems();
    assert_eq!(problems[0].kind, StatuslineProblemKind::AnchorMissing);
    assert!(!problems[0].is_fatal());
}

#[test]
fn an_insert_made_from_a_plugin_names_the_plugin() {
    let dir = scratch();
    write(
        &dir,
        "ui/p.lua",
        r#"
        rb.ui.statusline.register("bar", { left = { "one" } })
        rb.ui.statusline.segment("one", { render = function() return "1" end })
        rb.ui.statusline.segment("mine", { render = function() return "m" end })
        rb.ui.statusline.insert("bar", "left", "mine")
        "#,
    );
    let config = scratch();
    // The user's file replaces the group afterwards.
    write(
        &config,
        "init.lua",
        "rb.ui.statusline.patch('bar', { left = { 'one' } })",
    );
    let loaded = load_plan(&[session_plugin(&dir, "mine", json!({}))], &config);
    let found: Vec<_> = loaded
        .problems
        .iter()
        .filter(|p| p.message.contains("statusline.insert"))
        .collect();
    assert_eq!(found.len(), 1, "{:?}", loaded.problems);
    assert_eq!(found[0].plugin.as_deref(), Some("mine"));
    assert!(!found[0].error);
}

#[test]
fn the_bundled_plugins_load_with_nothing_to_report() {
    let config = scratch();
    let loaded = load_plan(&bundled(), &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
}

// --- statusline: segment min_width and group alignment ---------------------------

#[test]
fn a_segments_min_width_keeps_its_cells() {
    let host = host();
    run(
        &host,
        r#"
        rb.ui.statusline.segment("fixed", { render = function() return { text = "ab", min_width = 6 } end })
        rb.ui.statusline.register("pad", { left = { "fixed" }, right = { "fixed" } })
        "#,
    );
    let node = host
        .lua
        .load(r#"return rb.ui.statusline.render("pad", {}, 30)"#)
        .eval::<mlua::Value>()
        .unwrap();
    let text = match render_node_from_lua_value(node).unwrap() {
        RenderNode::Line(line) => line
            .spans
            .iter()
            .map(|s| s.text.clone())
            .collect::<String>(),
        other => panic!("{other:?}"),
    };
    assert!(text.contains("ab    "), "{text:?}");
}

#[test]
fn without_a_width_each_group_line_sits_at_its_own_side() {
    let host = host();
    run(
        &host,
        r#"
        rb.ui.statusline.segment("s", { render = function() return "x" end })
        rb.ui.statusline.register("sides", { left = { "s" }, center = { "s" }, right = { "s" } })
        "#,
    );
    let node = host
        .lua
        .load(r#"return rb.ui.statusline.render("sides", {})"#)
        .eval::<mlua::Value>()
        .unwrap();
    let RenderNode::HStack(stack) = render_node_from_lua_value(node).unwrap() else {
        panic!("an hstack of lines");
    };
    let aligns: Vec<_> = stack
        .children
        .iter()
        .map(|child| match child {
            RenderNode::Line(line) => line.align,
            other => panic!("{other:?}"),
        })
        .collect();
    use crate::render_tree::LineAlign::*;
    assert_eq!(aligns, [Left, Center, Right]);
}

// --- plugins use the same calls, as themselves ---------------------------------

#[test]
fn a_plugin_handler_runs_as_the_plugin_and_its_failure_names_it() {
    let dir = scratch();
    write(
        &dir,
        "ui/p.lua",
        r#"
        rb.ui.on("resize", function(ctx)
          rb.ui.notify({ text = "resized to " .. ctx.width })
        end)
        rb.ui.on("focus", function() error("plugin broke") end)
        local handle = rb.ui.on("notice", function() end)
        handle:remove()
        "#,
    );
    let config = scratch();
    let loaded = load_plan(&[session_plugin(&dir, "mine", json!({}))], &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let host = &loaded.host;

    assert!(host.wants_event("resize"));
    assert!(!host.wants_event("notice"), "a removed handler is gone");
    let errors = host.fire_event("resize", json!({ "width": 90, "height": 30 }), None);
    assert!(errors.is_empty(), "{errors:?}");
    let effects = host.registries.effects.drain();
    assert!(
        matches!(effects.as_slice(), [UiEffect::Notify(toast)] if toast.text == "resized to 90"),
        "{effects:?}"
    );

    let errors = host.fire_event("focus", json!({ "focused": true }), None);
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].owner, "plugin:mine");
    assert!(errors[0].message.contains("plugin broke"), "{errors:?}");
}

#[test]
fn a_plugin_can_open_a_picker() {
    let dir = scratch();
    write(
        &dir,
        "ui/p.lua",
        r#"
        picker_id = rb.ui.picker.open({ title = "t", items = {}, on_select = function() end })
        "#,
    );
    let config = scratch();
    let loaded = load_plan(&[session_plugin(&dir, "mine", json!({}))], &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let effects = loaded.host.registries.effects.drain();
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert!(matches!(&effects[0], UiEffect::OpenPicker(o) if o.id == "picker-1"));
}

#[test]
fn a_picker_takes_keys_of_its_own() {
    let dir = scratch();
    write(
        &dir,
        "ui/p.lua",
        r#"
        rb.ui.picker.open({ title = "t", items = {}, on_select = function() end,
            keys = { ["<C-t>"] = function(ctx) end, ["<f2>"] = function() end } })
        "#,
    );
    let config = scratch();
    let loaded = load_plan(&[session_plugin(&dir, "mine", json!({}))], &config);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    let effects = loaded.host.registries.effects.drain();
    let UiEffect::OpenPicker(spec) = effects.first().expect("picker opens") else {
        panic!("a picker opens");
    };
    let notations: Vec<&String> = spec.keys.keys().collect();
    assert_eq!(notations, ["<C-t>", "<F2>"], "stored by chord notation");
}

#[test]
fn a_picker_refuses_the_keys_it_keeps_and_bad_ones() {
    for (bad, needle) in [
        (
            "{ ['<Enter>'] = function() end }",
            "the picker keeps '<Enter>'",
        ),
        ("{ ['<C-p>'] = function() end }", "the picker keeps '<C-p>'"),
        ("{ ['<C-t>'] = 5 }", "must be a function"),
        ("{ gt = function() end }", "one chord"),
    ] {
        let dir = scratch();
        write(
            &dir,
            "ui/p.lua",
            &format!(
                "rb.ui.picker.open({{ title = \"t\", items = {{}}, on_select = function() end, keys = {bad} }})"
            ),
        );
        let config = scratch();
        let loaded = load_plan(&[session_plugin(&dir, "mine", json!({}))], &config);
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.error && p.message.contains(needle)),
            "{bad}: {:?}",
            loaded.problems
        );
    }
}

#[test]
fn every_new_binding_has_a_descriptor_that_names_the_ui_vm() {
    let host = host();
    let docs = rb_lua::doc::collect(&host.lua).expect("docs");
    let find = |path: &str| {
        docs.iter()
            .flat_map(|module| module.functions.iter())
            .find(|doc| doc.path == path)
            .unwrap_or_else(|| panic!("no descriptor for {path}"))
    };
    for path in [
        "rb.ui.statusline.insert",
        "rb.ui.picker.open",
        "rb.ui.picker.close",
        "rb.ui.input.get",
        "rb.ui.input.set",
        "rb.ui.input.insert",
        "rb.ui.input.submit",
        "rb.ui.clipboard.copy",
        "rb.ui.notify",
        "rb.ui.edit_file",
        "rb.ui.config_dir",
        "rb.ui.completion.register",
        "rb.ui.on",
        "rb.ui.off",
    ] {
        let doc = find(path);
        assert_eq!(doc.vms, [rb_lua::doc::VmKind::Ui], "{path}");
        assert!(!doc.description.is_empty(), "{path}");
    }
    assert_eq!(find("rb.ui.on").params.len(), 3);
    assert!(find("rb.ui.notify").params[0].ty.contains("timeout_ms"));
}

#[test]
fn edit_file_opens_what_is_there_and_refuses_what_is_not() {
    let host = host();
    let config = scratch();
    write(&config, "init.lua", "-- config\n");
    let init = config.join("init.lua");
    run(
        &host,
        &format!(
            r#"
            assert(rb.ui.edit_file({init:?}))
            assert(not rb.ui.edit_file("{}/no-such-file.lua"))
            "#,
            config.display()
        ),
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(effects.as_slice(), [UiEffect::EditFile(path)] if *path == init),
        "{effects:?}"
    );
    fails(&host, r#"rb.ui.edit_file("   ")"#);
    assert!(host.registries.effects.drain().is_empty());
}

#[test]
fn config_dir_answers_the_directory_the_host_was_built_with() {
    // A bare host was built without one.
    let bare = host();
    run(&bare, r#"assert(rb.ui.config_dir() == "")"#);

    let config = scratch();
    let loaded = load_plan(&[], &config);
    let dir: String = loaded
        .host
        .lua
        .load("return rb.ui.config_dir()")
        .eval()
        .unwrap();
    assert_eq!(dir, config.display().to_string());
}

// --- child agents: roster, steering, mentions, the submit hooks ---------------

fn bare() -> UiLuaHost {
    UiLuaHost::new().expect("host")
}

#[test]
fn agent_list_and_steer_read_the_mirror_and_queue_an_effect() {
    let host = bare();
    *host.registries.agents.lock().unwrap() =
        vec![json!({ "id": "c1", "run_id": "c1", "alias": "fix", "status": "running" })];
    run(
        &host,
        r#"
        local rows = rb.ui.agent.list()
        assert(#rows == 1 and rows[1].id == "c1" and rows[1].alias == "fix")
        rb.ui.agent.steer("c1", "use tabs")
        "#,
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(effects.as_slice(), [UiEffect::Steer { child_id, message }]
            if child_id == "c1" && message == "use tabs"),
        "{effects:?}"
    );
    for bad in [
        r#"rb.ui.agent.steer("", "m")"#,
        r#"rb.ui.agent.steer("c1", "  ")"#,
        r#"rb.ui.agent.steer("c1")"#,
    ] {
        fails(&host, bad);
    }
    assert!(host.registries.effects.drain().is_empty());
}

#[test]
fn agent_resume_apply_and_changes_queue_their_effects() {
    let host = bare();
    run(
        &host,
        r#"
        rb.ui.agent.resume("c1", "again")
        rb.ui.agent.apply("c1")
        rb.ui.agent.apply("c2", { paths = { "src/a.rs", " ", "src/b.rs" } })
        rb.ui.agent.apply("c3", { discard = true })
        rb.ui.agent.changes("c1")
        "#,
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(
            effects.as_slice(),
            [UiEffect::Resume { child_id, message },
             UiEffect::ApplyChild { child_id: a, paths: None, discard: false },
             UiEffect::ApplyChild { child_id: b, paths: Some(paths), discard: false },
             UiEffect::ApplyChild { child_id: c, paths: None, discard: true },
             UiEffect::ListChildChanges { child_id: listed }]
            if child_id == "c1" && message == "again"
                && a == "c1" && b == "c2" && c == "c3" && listed == "c1"
                && paths == &vec!["src/a.rs".to_string(), "src/b.rs".to_string()]
        ),
        "{effects:?}"
    );
    for bad in [
        r#"rb.ui.agent.resume("", "m")"#,
        r#"rb.ui.agent.resume("c1", "  ")"#,
        r#"rb.ui.agent.apply("")"#,
        r#"rb.ui.agent.apply("c1", { paths = {} })"#,
        r#"rb.ui.agent.apply("c1", { paths = { " " } })"#,
        r#"rb.ui.agent.apply("c1", { paths = "src/a.rs" })"#,
        r#"rb.ui.agent.apply("c1", { keep = true })"#,
        r#"rb.ui.agent.changes("")"#,
    ] {
        fails(&host, bad);
    }
    assert!(host.registries.effects.drain().is_empty());
}

#[test]
fn agent_open_and_back_queue_the_navigation_action() {
    let host = bare();
    run(
        &host,
        r#"
        rb.ui.agent.open("c1")
        rb.ui.agent.back()
        "#,
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(effects.as_slice(), [UiEffect::AgentNav(open), UiEffect::AgentNav(back)]
            if open == "agent.open.c1" && back == "agent.back"),
        "{effects:?}"
    );
    fails(&host, r#"rb.ui.agent.open("")"#);
    assert!(host.registries.effects.drain().is_empty());
}

#[test]
fn request_redraw_after_queues_a_clamped_wake() {
    let host = bare();
    run(
        &host,
        "rb.ui.request_redraw_after(1) rb.ui.request_redraw_after(1000) \
         rb.ui.request_redraw_after(1234.5) rb.ui.request_redraw_after(-3.5) \
         rb.ui.request_redraw_after(1e300)",
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(
            effects.as_slice(),
            [
                UiEffect::RedrawAfter(16),
                UiEffect::RedrawAfter(1000),
                UiEffect::RedrawAfter(1235),
                UiEffect::RedrawAfter(16),
                UiEffect::RedrawAfter(60_000),
            ]
        ),
        "{effects:?}"
    );
    fails(&host, "rb.ui.request_redraw_after()");
    fails(&host, "rb.ui.request_redraw_after(0/0)");
    fails(&host, "rb.ui.request_redraw_after(math.huge)");
    assert!(host.registries.effects.drain().is_empty());
}

#[test]
fn mention_sources_give_entries_and_a_bad_one_costs_only_itself() {
    let host = bare();
    run(
        &host,
        r#"
        rb.ui.mention.register("good", function(query, ctx)
          return {
            { label = "@fix", insert = "fix ", detail = "agent · m" },
            { label = "plain\nlabel" },
            { label = query .. ":" .. ctx.input },
          }
        end)
        rb.ui.mention.register("bad", function() return { { insert = "x" } } end)
        rb.ui.mention.register("odd", function() return 5 end)
        "#,
    );
    assert!(host.has_mention_sources());
    let (entries, errors) = host.call_mention_sources("q", &json!({ "input": "@q" }));
    let labels: Vec<_> = entries.iter().map(|(_, e)| e.label.as_str()).collect();
    assert_eq!(labels, ["@fix", "plain label", "q:@q"]);
    assert_eq!(entries[0].1.insert, "fix ");
    assert_eq!(entries[0].1.detail.as_deref(), Some("agent · m"));
    assert_eq!(
        entries[1].1.insert, "plain label",
        "insert defaults to the label"
    );
    assert_eq!(entries[0].0, "good", "each entry is tagged with its source");
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors[0].message.contains("'label' is required"),
        "{errors:?}"
    );
    assert!(errors[1].message.contains("list of entries"), "{errors:?}");

    fails(
        &host,
        r#"rb.ui.mention.register("Bad Name", function() end)"#,
    );
}

#[test]
fn mention_collect_runs_the_sources_with_the_ctx_and_names_their_source() {
    let host = bare();
    run(
        &host,
        r#"
        seen = {}
        rb.ui.mention.register("good", function(query, ctx)
          seen[#seen + 1] = query .. "|" .. ctx.input .. "|" .. tostring(ctx.trigger)
          return { { label = "@fix", insert = "fix ", detail = "agent · m" } }
        end)
        rb.ui.mention.register("bad", function() error("no entries today") end)
        assert(rb.ui.mention.has_sources())
        "#,
    );
    run(
        &host,
        r#"
        local out = rb.ui.mention.collect("q", { input = "@q", trigger = 1 })
        assert(#out == 1, #out)
        assert(out[1].label == "@fix" and out[1].insert == "fix ")
        assert(out[1].detail == "agent · m" and out[1].source == "good")
        "#,
    );
    assert_eq!(
        host.lua.load("return seen[1]").eval::<String>().unwrap(),
        "q|@q|1"
    );
    // A source that fails costs itself: its error waits in the queue the
    // runtime reports, and the good entries still came back.
    let failures = std::mem::take(&mut *host.registries.handler_failures.lock().unwrap());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].event, "mention source bad");
    assert!(
        failures[0].message.contains("no entries today"),
        "{failures:?}"
    );
}

#[test]
fn mention_collect_without_a_ctx_takes_the_runtime_state_and_no_sources_answers_empty() {
    let host = bare();
    host.registries.picker_ctx.lock().unwrap().session_id = Some("s-7".into());
    {
        let mut mirror = host.registries.input.lock().unwrap();
        mirror.text = "see @qu".into();
        mirror.cursor = "see @qu".len();
    }
    run(
        &host,
        r#"
        assert(not rb.ui.mention.has_sources())
        assert(#rb.ui.mention.collect("") == 0)
        rb.ui.mention.register("one", function(query, ctx)
          return { { label = ctx.session_id .. ":" .. ctx.input } }
        end)
        local out = rb.ui.mention.collect("qu")
        assert(#out == 1 and out[1].label == "s-7:see @qu", out[1] and out[1].label)
        "#,
    );
}

#[test]
fn files_scan_lists_the_working_directory_and_takes_a_root_of_its_own() {
    let host = bare();
    let dir = tempfile::TempDir::new().unwrap();
    let nested = dir.path().join("src");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.path().join("a.txt"), "a").unwrap();
    std::fs::write(dir.path().join(".hidden"), "no").unwrap();
    // Without a working directory there is nothing to say but that.
    fails(&host, "rb.ui.files.scan()");
    host.registries.picker_ctx.lock().unwrap().working_dir = Some(dir.path().display().to_string());
    run(
        &host,
        r#"
        local paths = rb.ui.files.scan()
        assert(#paths == 2, table.concat(paths, ", "))
        assert(paths[1] == "a.txt" and paths[2] == "src/main.rs")
        "#,
    );
    // A named root is a path of its own, not one under the working dir.
    let nested = nested.display().to_string();
    run(
        &host,
        &format!(
            r#"
            local src = rb.ui.files.scan({{ root = "{nested}" }})
            assert(#src == 1 and src[1] == "main.rs")
            "#
        ),
    );
}

#[test]
fn submit_hooks_run_by_priority_and_a_steer_ends_the_chain() {
    let host = bare();
    run(
        &host,
        r#"
        rb.ui.on_submit(function(text) return { text = text .. "2" } end, { priority = 20 })
        rb.ui.on_submit(function(text) return { text = text .. "1" } end, { priority = 10 })
        rb.ui.on_submit(function() return nil end, { priority = 15 })
        "#,
    );
    let ctx = json!({ "session_id": "s" });
    let (outcome, errors) = host.run_submit_hooks("t", &ctx);
    assert_eq!(outcome, SubmitOutcome::Rewrite("t12".into()));
    assert!(errors.is_empty());

    run(
        &host,
        r#"
        handle = rb.ui.on_submit(function(text)
          return { steer = { child_id = "c1", message = "got " .. text } }
        end, { priority = 12 })
        rb.ui.on_submit(function() error("late") end, { priority = 99 })
        "#,
    );
    let (outcome, errors) = host.run_submit_hooks("t", &ctx);
    assert_eq!(
        outcome,
        SubmitOutcome::Steer {
            child_id: "c1".into(),
            message: "got t1".into()
        }
    );
    assert!(errors.is_empty(), "the chain ended before the failing hook");

    run(&host, "handle:remove()");
    let (outcome, errors) = host.run_submit_hooks("t", &ctx);
    assert_eq!(outcome, SubmitOutcome::Rewrite("t12".into()));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].message.contains("late"), "{errors:?}");
}

#[test]
fn a_submit_hook_that_answers_wrongly_passes_the_message_through() {
    let host = bare();
    for answer in [
        "5",
        "{ text = 'a', steer = { child_id = 'c', message = 'm' } }",
        "{ steer = { child_id = 'c' } }",
        "{ steer = { child_id = 'c', message = 'm', extra = 1 } }",
        "{ other = 1 }",
    ] {
        host.registries
            .submit_hooks
            .lock()
            .unwrap()
            .clear_for_test();
        run(
            &host,
            &format!("rb.ui.on_submit(function() return {answer} end)"),
        );
        let (outcome, errors) = host.run_submit_hooks("t", &json!({}));
        assert_eq!(outcome, SubmitOutcome::Pass, "{answer}");
        assert_eq!(errors.len(), 1, "{answer}: {errors:?}");
    }
}

#[test]
fn focus_panel_checks_the_panel_and_cursor_row_follows_the_wrap() {
    let host = bare();
    run(
        &host,
        r#"rb.ui.panel.register("agents", { render = function() return { kind = "text", text = "x" } end })"#,
    );
    run(&host, r#"rb.ui.focus.panel("agents"); rb.ui.focus.input()"#);
    fails(&host, r#"rb.ui.focus.panel("nope")"#);
    let effects = host.registries.effects.drain();
    assert!(
        matches!(effects.as_slice(), [UiEffect::Focus(Some(id)), UiEffect::Focus(None)] if id == "agents"),
        "{effects:?}"
    );

    // 12 characters wrap at width 5 into "aaaaa", "bbbbb", "cc".
    *host.registries.input.lock().unwrap() = InputMirror {
        text: "aaaaabbbbbcc".into(),
        browsing_history: false,
        cursor: 7,
        selection: None,
    };
    host.registries
        .input_width
        .store(5, std::sync::atomic::Ordering::Relaxed);
    run(
        &host,
        "local r, n = rb.ui.input.cursor_row(); assert(r == 1 and n == 3, r .. '/' .. n)",
    );
    host.registries.input.lock().unwrap().cursor = 0;
    run(
        &host,
        "local r, n = rb.ui.input.cursor_row(); assert(r == 0 and n == 3)",
    );
    host.registries.input.lock().unwrap().cursor = 12;
    run(
        &host,
        "local r, n = rb.ui.input.cursor_row(); assert(r == 2 and n == 3)",
    );
}

// --- rb.ui.question: the vm of the card in front, and the answer API ------

use rb_schema::question::{AskOption, AskType, Question, QuestionKind, QuestionOption};

/// The model's `ask` waiting on a card.
fn asking() -> Question {
    Question {
        id: "q-4".to_string(),
        session_id: Some("s-1".to_string()),
        kind: QuestionKind::Model,
        title: "The agent asks for input".to_string(),
        body: "Answer what it asked.".to_string(),
        options: vec![
            QuestionOption {
                submits: true,
                ..QuestionOption::new("submit", "Submit")
            },
            QuestionOption::new("decline", "Decline to answer"),
        ],
        default: "decline".to_string(),
        source: Some("researcher".to_string()),
        fields: Vec::new(),
        url: None,
        items: vec![
            rb_schema::question::AskItem {
                header: "Auth".to_string(),
                question: "Which login should the CLI use?".to_string(),
                kind: AskType::Select,
                options: vec![
                    AskOption {
                        label: "OAuth".to_string(),
                        description: None,
                        preview: None,
                        recommended: true,
                    },
                    AskOption {
                        label: "API key".to_string(),
                        description: None,
                        preview: None,
                        recommended: false,
                    },
                ],
                allow_other: true,
                placeholder: None,
                multiline: false,
            },
            rb_schema::question::AskItem {
                header: "Branch".to_string(),
                question: "What should the branch be called?".to_string(),
                kind: AskType::Text,
                options: Vec::new(),
                allow_other: false,
                placeholder: Some("branch name".to_string()),
                multiline: false,
            },
        ],
    }
}

fn waiting(host: &UiLuaHost, question: Question) {
    *host.registries.questions.lock().unwrap() = crate::runtime::QuestionTable::of(&[question]);
}

#[test]
fn question_view_returns_the_front_vm_or_nil() {
    let host = bare();
    run(&host, "local vm = rb.ui.question.view(); assert(vm == nil)");
    waiting(&host, asking());
    run(
        &host,
        r#"
        local vm = rb.ui.question.view()
        assert(vm.v == 1 and vm.id == "q-4" and vm.kind == "model")
        assert(vm.title == "The agent asks for input")
        assert(vm.body == "Answer what it asked.")
        assert(vm.source == "researcher" and vm.url == nil)
        assert(vm.default == "decline")
        assert(vm.options[1].id == "submit" and vm.options[1].label == "Submit")
        assert(vm.options[1].submits == true and vm.options[2].submits == false)
        assert(#vm.fields == 0, "an ask carries no fields")
        assert(#vm.items == 2)
        assert(vm.items[1].header == "Auth" and vm.items[1].type == "select")
        assert(vm.items[1].question == "Which login should the CLI use?")
        assert(vm.items[1].allow_other == true and vm.items[1].multiline == false)
        assert(vm.items[1].options[1].label == "OAuth")
        assert(vm.items[1].options[1].recommended == true)
        assert(vm.items[2].type == "text" and vm.items[2].placeholder == "branch name")
        assert(vm.ui == nil, "the card's own state belongs to whoever draws it")
        "#,
    );
}

#[test]
fn question_answer_and_decline_queue_the_effect() {
    let host = bare();
    waiting(&host, asking());
    run(
        &host,
        r#"
        local ok = rb.ui.question.answer("q-4", {
            choice = "submit",
            values = { answers = { { answer = "OAuth" }, { answer = "nd-ask" } } },
        })
        assert(ok == true)
        assert(rb.ui.question.decline("q-4") == true)
        "#,
    );
    let effects = host.registries.effects.drain();
    assert!(
        matches!(
            effects.as_slice(),
            [
                UiEffect::AnswerQuestion { id, choice, values },
                UiEffect::AnswerQuestion { id: back, choice: declined, values: none }
            ]
            if id == "q-4"
                && choice == "submit"
                && values.as_ref().is_some_and(|v| v.get("answers").is_some())
                && back == "q-4"
                && declined == "decline"
                && none.is_none()
        ),
        "{effects:?}"
    );
}

#[test]
fn question_answer_refusals_name_what_is_wrong() {
    let host = bare();
    waiting(&host, asking());
    run(
        &host,
        r#"
        local ok, err = rb.ui.question.answer("q-9", { choice = "submit" })
        assert(ok == nil and err:match("no question 'q%-9'"), err)
        ok, err = rb.ui.question.answer("q-4", { choice = "nope" })
        assert(ok == nil and err:match("no option 'nope'"), err)
        ok, err = rb.ui.question.answer("q-4", {})
        assert(ok == nil and err:match("`choice`"), err)
        ok, err = rb.ui.question.answer("q-4", { choice = "submit", values = "no" })
        assert(ok == nil and err:match("named values"), err)
        ok, err = rb.ui.question.decline("q-9")
        assert(ok == nil and err:match("no question 'q%-9'"), err)
        "#,
    );
    assert!(
        host.registries.effects.drain().is_empty(),
        "nothing a call refused was sent"
    );
}
