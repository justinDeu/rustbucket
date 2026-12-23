//! `rb.agents` in a session VM.

use crate::script::LuaHost;
use mlua::{Table, Value};
use rb_agent::agents::{
    AgentContext, AgentDefinition, AgentPrompt, ApprovalRouting, PermissionCombineMode,
    SpawnAllowList, ToolCapability,
};
use rb_lua::attribution::{Owner, Root, chunk};
use rb_lua::plugin_api::{KnownPlugin, PluginApi};
use rb_lua::runtime_path::PluginRoot;
use rb_schema::model::ReasoningEffort;
use rb_schema::session::SpawnIsolation;

fn host() -> LuaHost {
    LuaHost::new().expect("host")
}

fn run(host: &LuaHost, source: &str) -> mlua::Result<()> {
    host.lua().load(source).exec()
}

/// Run `source` as the entry script of plugin `plugin`.
fn as_plugin(host: &LuaHost, plugin: &str, source: &str) -> mlua::Result<()> {
    host.vm_for_tests()
        .with_root(Root::new(Owner::Plugin(plugin.to_string()), "test"), || {
            host.lua()
                .load(source)
                .set_name(chunk::bundled(plugin, "plugin/test.lua"))
                .exec()
        })
}

/// Tell the VM that `plugins` hold the `agent_patch` grant for every agent,
/// so a patch of another owner's agent passes the grant check.
fn grant_agent_patch(host: &LuaHost, plugins: &[&str], agent: &str) {
    let info = serde_json::json!({
        "grants": [{ "grant": "agent_patch", "id": agent, "state": "approved" }],
    });
    PluginApi::of(host.lua()).set_plugins(
        plugins
            .iter()
            .map(|name| KnownPlugin {
                name: name.to_string(),
                info: info.clone(),
                root: PluginRoot::Dir(std::path::PathBuf::new()),
                opts: Default::default(),
            })
            .collect(),
    );
}

fn agent(host: &LuaHost, name: &str) -> AgentDefinition {
    host.agents_registry()
        .lock()
        .unwrap()
        .get_agent(name)
        .cloned()
        .unwrap_or_else(|| panic!("no agent {name}"))
}

#[test]
fn register_and_get_round_trip_with_the_owner() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("explore", {
          label = "Explore",
          description = "read-only",
          prompt = "explore code",
          tools = { "read_file", "search" },
          permission = { mode = "plan" },
        })
    "#,
    )
    .expect("register ok");

    let a = agent(&host, "explore");
    assert_eq!(a.label, "Explore");
    assert_eq!(a.permission.mode.as_deref(), Some("plan"));
    assert_eq!(
        a.permission.combine_with_parent,
        PermissionCombineMode::Veto
    );
    assert_eq!(a.permission.approvals, ApprovalRouting::Bubble);
    assert!(matches!(
        &a.tools,
        ToolCapability::Named { names } if names == &["read_file", "search"]
    ));

    let view: Table = host
        .lua()
        .load(r#"return rb.agents.get("explore")"#)
        .eval()
        .expect("get ok");
    assert_eq!(view.get::<String>("name").unwrap(), "explore");
    assert_eq!(view.get::<String>("owner").unwrap(), "user");
    assert_eq!(view.get::<Table>("patched_by").unwrap().len().unwrap(), 0);
}

#[test]
fn get_is_nil_for_an_unknown_name() {
    let host = host();
    let got: Value = host
        .lua()
        .load(r#"return rb.agents.get("ghost")"#)
        .eval()
        .expect("no error");
    assert!(got.is_nil());
}

#[test]
fn list_names_owner_and_patchers() {
    let host = host();
    as_plugin(
        &host,
        "kit",
        r#"rb.agents.register("scout", { prompt = "p", description = "looks" })"#,
    )
    .unwrap();
    run(&host, r#"rb.agents.patch("scout", { label = "Scout" })"#).unwrap();
    let rows: Table = host
        .lua()
        .load("return rb.agents.list()")
        .eval()
        .expect("list");
    assert_eq!(rows.len().unwrap(), 1);
    let row: Table = rows.get(1).unwrap();
    assert_eq!(row.get::<String>("name").unwrap(), "scout");
    assert_eq!(row.get::<String>("owner").unwrap(), "plugin:kit");
    assert_eq!(row.get::<String>("description").unwrap(), "looks");
    let patched: Vec<String> = row
        .get::<Table>("patched_by")
        .unwrap()
        .sequence_values()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(patched, ["user"]);
    assert_eq!(agent(&host, "scout").label, "Scout");
}

#[test]
fn function_prompt_gets_per_agent_name() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("explore", { prompt = function() return "explore code" end })
        rb.agents.register("planner", { prompt = function() return "plan code" end })
    "#,
    )
    .unwrap();
    let name = |agent_name: &str| match agent(&host, agent_name).prompt {
        AgentPrompt::LuaFunction { name } => name,
        other => panic!("expected a function prompt, got {other:?}"),
    };
    // Each function prompt is keyed by its agent name, so two agents with
    // function prompts do not collide.
    assert!(name("explore").starts_with("agent.explore.prompt."));
    assert!(name("planner").starts_with("agent.planner.prompt."));
    // A patch that hands the copy back keeps the function and its key; one
    // that gives another function changes the prompt.
    let before = name("explore");
    run(
        &host,
        r#"rb.agents.patch("explore", function(spec) spec.label = "E" return spec end)"#,
    )
    .unwrap();
    assert_eq!(name("explore"), before);
    run(
        &host,
        r#"rb.agents.patch("explore", { prompt = function() return "other" end })"#,
    )
    .unwrap();
    assert_ne!(name("explore"), before);
}

#[test]
fn a_table_patch_merges_model_and_keeps_the_rest() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("explore", {
          prompt = "p",
          model = { temperature = 0.0, max_tokens = 4096 },
          tools = { "read_file" },
        })
        rb.agents.patch("explore", { model = { max_tokens = 8192 } })
    "#,
    )
    .expect("patch ok");
    let a = agent(&host, "explore");
    assert_eq!(a.model.temperature, Some(0.0), "temperature preserved");
    assert_eq!(a.model.max_tokens, Some(8192), "max_tokens replaced");
}

/// Regression: a table patch of `prompt`, `tools` or `spawn.allow` failed,
/// because the definition holds them as tagged objects and the patch holds
/// Lua's own forms.
#[test]
fn a_table_patch_replaces_prompt_tools_and_the_spawn_list() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("a", { prompt = "old", tools = { "read_file" } })
        rb.agents.patch("a", {
          prompt = "new",
          tools = "*",
          spawn = { allow = { "b" }, max_depth = 2 },
        })
        rb.agents.register("b", { prompt = "b" })
    "#,
    )
    .expect("patch ok");
    let a = agent(&host, "a");
    assert_eq!(a.prompt, AgentPrompt::Text { text: "new".into() });
    assert_eq!(a.tools, ToolCapability::All);
    assert_eq!(
        a.spawn.allow,
        SpawnAllowList::Named {
            names: vec!["b".into()]
        }
    );
    assert_eq!(a.spawn.max_depth, 2);
    run(&host, r#"rb.agents.patch("a", { tools = { "grep" } })"#).unwrap();
    assert!(matches!(
        agent(&host, "a").tools,
        ToolCapability::Named { ref names } if names == &["grep"]
    ));
}

#[test]
fn a_function_patch_edits_a_copy() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("a", { prompt = "p", model = { max_tokens = 1 } })
        rb.agents.patch("a", function(spec)
          spec.model.max_tokens = 99
          return spec
        end)
    "#,
    )
    .unwrap();
    assert_eq!(agent(&host, "a").model.max_tokens, Some(99));
}

#[test]
fn model_reads_reasoning_effort() {
    let host = host();
    run(
        &host,
        r#"rb.agents.register("explore", { prompt = "p", model = { reasoning_effort = "low" } })"#,
    )
    .unwrap();
    assert_eq!(
        agent(&host, "explore").model.reasoning_effort,
        Some(ReasoningEffort::Low)
    );
    let err = run(
        &host,
        r#"rb.agents.register("bad", { prompt = "p", model = { reasoning_effort = "lots" } })"#,
    )
    .expect_err("an unknown level is rejected");
    assert!(err.to_string().contains("reasoning_effort"), "{err}");
}

#[test]
fn invalid_combine_with_parent_and_unknown_patch_are_errors() {
    let host = host();
    let err = run(
        &host,
        r#"rb.agents.register("bad", { permission = { combine_with_parent = "ignore" } })"#,
    )
    .expect_err("expected error");
    assert!(err.to_string().contains("combine_with_parent"), "{err}");
    let err =
        run(&host, r#"rb.agents.patch("ghost", { label = "x" })"#).expect_err("expected error");
    assert!(err.to_string().contains("unknown agent ghost"), "{err}");
}

#[test]
fn spawn_star_means_all_and_max_depth_is_checked_not_wrapped() {
    let host = host();
    run(
        &host,
        r#"rb.agents.register("planner", { prompt = "plan", spawn = { allow = "*", max_depth = 255 } })"#,
    )
    .unwrap();
    let a = agent(&host, "planner");
    assert_eq!(a.spawn.allow, SpawnAllowList::All);
    assert_eq!(a.spawn.max_depth, 255);
    // 256 used to wrap to 0, which silently forbade spawning.
    let err = run(
        &host,
        r#"rb.agents.register("deep", { prompt = "p", spawn = { allow = "*", max_depth = 256 } })"#,
    )
    .expect_err("over 255");
    assert!(err.to_string().contains("at most 255"), "{err}");
}

#[test]
fn limits_max_turns_round_trips_and_is_checked() {
    let host = host();
    run(
        &host,
        r#"rb.agents.register("scout", { prompt = "look", limits = { max_turns = 40 } })"#,
    )
    .expect("register ok");
    assert_eq!(agent(&host, "scout").limits.max_turns, Some(40));
    // The view answers the same table, so a patch can read and change it.
    let view: Table = host
        .lua()
        .load(r#"return rb.agents.get("scout")"#)
        .eval()
        .expect("get ok");
    let limits = view.get::<Table>("limits").unwrap();
    assert_eq!(limits.get::<u32>("max_turns").unwrap(), 40);
    run(
        &host,
        r#"rb.agents.patch("scout", { limits = { max_turns = 60 } })"#,
    )
    .expect("patch ok");
    assert_eq!(agent(&host, "scout").limits.max_turns, Some(60));
    // An agent that sets no limits has no cap of its own.
    run(&host, r#"rb.agents.register("plain", { prompt = "p" })"#).unwrap();
    assert_eq!(agent(&host, "plain").limits.max_turns, None);
}

#[test]
fn limits_max_turns_refuses_what_it_cannot_read() {
    let host = host();
    for (source, what) in [
        (
            r#"rb.agents.register("a", { limits = 3 })"#,
            "must be a table",
        ),
        (
            r#"rb.agents.register("a", { limits = { max_requests = 5 } })"#,
            "expected max_turns",
        ),
        (
            r#"rb.agents.register("a", { limits = { max_turns = 0 } })"#,
            "whole number in 1",
        ),
        (
            r#"rb.agents.register("a", { limits = { max_turns = 1.5 } })"#,
            "whole number in 1",
        ),
        (
            r#"rb.agents.register("a", { limits = { max_turns = "many" } })"#,
            "whole number in 1",
        ),
    ] {
        let err = run(&host, source).expect_err("refused");
        assert!(err.to_string().contains(what), "{err}");
    }
}

#[test]
fn isolation_round_trips_and_refuses_anything_else() {
    let host = host();
    run(
        &host,
        r#"rb.agents.register("iso", { prompt = "p", isolation = "worktree" })"#,
    )
    .expect("register ok");
    assert_eq!(agent(&host, "iso").isolation, SpawnIsolation::Worktree);
    let view: Table = host
        .lua()
        .load(r#"return rb.agents.get("iso")"#)
        .eval()
        .expect("get ok");
    assert_eq!(view.get::<String>("isolation").unwrap(), "worktree");
    run(&host, r#"rb.agents.patch("iso", { isolation = "shared" })"#).expect("patch ok");
    assert_eq!(agent(&host, "iso").isolation, SpawnIsolation::Shared);
    run(
        &host,
        r#"rb.agents.patch("iso", { isolation = "project_worktree" })"#,
    )
    .expect("patch ok");
    assert_eq!(
        agent(&host, "iso").isolation,
        SpawnIsolation::ProjectWorktree
    );
    run(&host, r#"rb.agents.register("plain", { prompt = "p" })"#).unwrap();
    assert_eq!(agent(&host, "plain").isolation, SpawnIsolation::Shared);
    let err = run(
        &host,
        r#"rb.agents.register("a", { prompt = "p", isolation = "copy" })"#,
    )
    .expect_err("refused");
    assert!(err.to_string().contains("agent.isolation"), "{err}");
    let err = run(
        &host,
        r#"rb.agents.register("a", { prompt = "p", isolation = 1 })"#,
    )
    .expect_err("refused");
    assert!(err.to_string().contains("agent.isolation"), "{err}");
}

#[test]
fn two_plugins_that_both_replace_a_prompt_fail_naming_both() {
    let host = host();
    grant_agent_patch(&host, &["one", "two"], "a");
    as_plugin(
        &host,
        "base",
        r#"rb.agents.register("a", { prompt = "p" })"#,
    )
    .unwrap();
    as_plugin(&host, "one", r#"rb.agents.patch("a", { prompt = "one" })"#).unwrap();
    let err = as_plugin(&host, "two", r#"rb.agents.patch("a", { prompt = "two" })"#)
        .expect_err("a second plugin may not replace the prompt");
    let message = err.to_string();
    assert!(
        message.contains("plugin:one") && message.contains("plugin:two"),
        "{message}"
    );
    assert_eq!(
        agent(&host, "a").prompt,
        AgentPrompt::Text { text: "one".into() }
    );
    // The same plugin may patch it again, other fields are open to all, and
    // the user's file may replace what a plugin did.
    as_plugin(
        &host,
        "one",
        r#"rb.agents.patch("a", { prompt = "again" })"#,
    )
    .unwrap();
    as_plugin(&host, "two", r#"rb.agents.patch("a", { label = "L" })"#).unwrap();
    run(&host, r#"rb.agents.patch("a", { prompt = "mine" })"#).unwrap();
    assert_eq!(agent(&host, "a").label, "L");
}

#[test]
fn unregister_and_clear_all_follow_ownership() {
    let host = host();
    as_plugin(
        &host,
        "kit",
        r#"rb.agents.register("own", { prompt = "p" })"#,
    )
    .unwrap();
    run(&host, r#"rb.agents.register("mine", { prompt = "p" })"#).unwrap();
    let err = as_plugin(&host, "other", r#"rb.agents.unregister("own")"#).expect_err("not theirs");
    assert!(err.to_string().contains("belongs to plugin:kit"), "{err}");
    as_plugin(&host, "kit", r#"rb.agents.unregister("own")"#).unwrap();
    assert!(
        host.agents_registry()
            .lock()
            .unwrap()
            .get_agent("own")
            .is_none()
    );
    let err = as_plugin(&host, "kit", "rb.agents.clear_all()").expect_err("user only");
    assert!(err.to_string().contains("only the user's"), "{err}");
    run(&host, r#"rb.agents.unregister("mine")"#).unwrap();
    run(&host, r#"rb.agents.register("x", { prompt = "p" })"#).unwrap();
    run(&host, "rb.agents.clear_all()").unwrap();
    assert!(
        host.agents_registry()
            .lock()
            .unwrap()
            .list_agents()
            .is_empty()
    );
}

#[test]
fn load_markdown_registers_and_returns_the_name() {
    let host = host();
    let name: String = host
        .lua()
        .load(
            r#"return rb.agents.load_markdown(
              "---\ndescription: Reads code\ntools: Read, grep\n---\nYou read code.\n",
              { name = "scout", tool_map = { Read = "read_file" } })"#,
        )
        .eval()
        .expect("load ok");
    assert_eq!(name, "scout");
    let a = agent(&host, "scout");
    assert_eq!(a.description, "Reads code");
    assert!(matches!(
        a.tools,
        ToolCapability::Named { ref names } if names == &["read_file", "grep"]
    ));
    // A plugin's agent is named after the plugin.
    as_plugin(
        &host,
        "kit",
        r#"rb.agents.load_markdown("---\nname: helper\n---\nHelp.\n")"#,
    )
    .unwrap();
    assert_eq!(
        agent(&host, "kit:helper").prompt,
        AgentPrompt::Text {
            text: "Help.".into()
        }
    );
    let err = run(
        &host,
        r#"rb.agents.load_markdown("no prompt here", { bogus = 1 })"#,
    )
    .expect_err("unknown option");
    assert!(err.to_string().contains("bogus"), "{err}");
    let err =
        run(&host, r#"rb.agents.load_markdown("---\nname: x\n---\n")"#).expect_err("no prompt");
    assert!(err.to_string().contains("no prompt"), "{err}");
}

#[test]
fn a_fork_registration_takes_only_its_context() {
    let host = host();
    run(
        &host,
        r#"
        rb.agents.register("fork", {
          description = "Continues from your current context on a side task.",
          context = "fork",
        })
    "#,
    )
    .expect("register ok");
    let a = agent(&host, "fork");
    assert_eq!(a.context, AgentContext::Fork);
    // The view writes the context as the string it reads.
    let view: String = host
        .lua()
        .load(r#"return rb.agents.get("fork").context"#)
        .eval()
        .expect("get ok");
    assert_eq!(view, "fork");
}

#[test]
fn a_registration_without_a_context_is_a_task_agent() {
    let host = host();
    run(&host, r#"rb.agents.register("plain", { prompt = "p" })"#).expect("register ok");
    assert_eq!(agent(&host, "plain").context, AgentContext::Task);
    run(
        &host,
        r#"rb.agents.register("said", { prompt = "p", context = "task" })"#,
    )
    .expect("register ok");
    assert_eq!(agent(&host, "said").context, AgentContext::Task);
}

#[test]
fn a_fork_may_not_name_a_prompt_tools_or_model() {
    let host = host();
    for (field, value) in [
        ("prompt", "\"do things\""),
        ("tools", "{ \"read_file\" }"),
        ("model", "{ name = \"claude-haiku-4-5-20251001\" }"),
    ] {
        let source = format!(
            "rb.agents.register(\"forky\", {{ description = \"d\", context = \"fork\", \
             {field} = {value} }})"
        );
        let err = run(&host, &source).expect_err("refused");
        assert!(
            err.to_string()
                .contains(&format!("a fork agent may not set {field}")),
            "{field}: {err}"
        );
    }
    assert!(
        host.agents_registry()
            .lock()
            .unwrap()
            .get_agent("forky")
            .is_none()
    );
}

#[test]
fn the_old_context_table_form_is_a_load_error() {
    let host = host();
    let err = run(
        &host,
        r#"
        rb.agents.register("old", {
          prompt = "p",
          context = { parent = "task_only", shared = true },
        })
    "#,
    )
    .expect_err("the table form is gone");
    assert!(
        err.to_string().contains("context = \"fork\""),
        "the error names the new form: {err}"
    );
    let err = run(
        &host,
        r#"rb.agents.register("odd", { prompt = "p", context = "summary" })"#,
    )
    .expect_err("not a context");
    assert!(err.to_string().contains("\"task\" or \"fork\""), "{err}");
}

#[test]
fn a_patch_may_not_turn_a_shaped_agent_into_a_fork() {
    let host = host();
    run(&host, r#"rb.agents.register("plain", { prompt = "p" })"#).expect("register ok");
    let err = run(&host, r#"rb.agents.patch("plain", { context = "fork" })"#)
        .expect_err("a fork names none of its own");
    assert!(
        err.to_string().contains("a fork agent may not set prompt"),
        "{err}"
    );
    // An agent with none of the three may become a fork, and back.
    run(
        &host,
        r#"rb.agents.register("bare", { description = "d" })"#,
    )
    .expect("register ok");
    run(&host, r#"rb.agents.patch("bare", { context = "fork" })"#).expect("patch ok");
    assert_eq!(agent(&host, "bare").context, AgentContext::Fork);
    run(
        &host,
        r#"rb.agents.patch("bare", { context = "task", prompt = "p" })"#,
    )
    .expect("patch back");
    assert_eq!(agent(&host, "bare").context, AgentContext::Task);
}
