//! `rb.commands` and `rb.skills` in a session VM.

use super::RunRequest;
use crate::commands::{Effect, Registered};
use crate::script::LuaHost;
use mlua::Table;
use rb_lua::attribution::{Owner, Root, chunk};
use rb_schema::ipc::{CommandComplete, CommandOrigin};
use std::sync::Arc;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_util::sync::CancellationToken;

fn host() -> LuaHost {
    LuaHost::new().expect("host")
}

fn run(host: &LuaHost, source: &str) -> mlua::Result<()> {
    host.lua().load(source).exec()
}

fn as_plugin(host: &LuaHost, plugin: &str, source: &str) -> mlua::Result<()> {
    host.vm_for_tests()
        .with_root(Root::new(Owner::Plugin(plugin.to_string()), "test"), || {
            host.lua()
                .load(source)
                .set_name(chunk::bundled(plugin, "plugin/test.lua"))
                .exec()
        })
}

fn registered(host: &LuaHost, name: &str) -> Registered {
    host.commands()
        .registry
        .lock()
        .unwrap()
        .get(name)
        .cloned()
        .unwrap_or_else(|| panic!("no command {name}"))
}

fn names(host: &LuaHost) -> Vec<String> {
    host.commands()
        .registry
        .lock()
        .unwrap()
        .entries()
        .iter()
        .map(|e| e.name.clone())
        .collect()
}

#[test]
fn a_user_command_has_a_bare_name_and_a_plugin_command_its_plugin_in_front() {
    let host = host();
    run(
        &host,
        r#"rb.commands.register("hello", {
             description = "Say hello",
             arg_hint = "<who>",
             aliases = { "hi" },
             hidden = true,
             args = {
               { name = "who", required = true, description = "to whom", complete = { "world", "all" } },
               { name = "where", complete = "files" },
             },
             run = function(ctx) end,
           })"#,
    )
    .unwrap();
    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("hello", { description = "Plugin hello", run = function() end })"#,
    )
    .unwrap();
    assert_eq!(names(&host), ["hello", "kit:hello"]);

    let user = registered(&host, "hello");
    assert_eq!(user.owner, "user");
    assert_eq!(user.plugin, None);
    assert_eq!(user.spec.arg_hint.as_deref(), Some("<who>"));
    assert_eq!(user.spec.aliases, ["hi"]);
    assert!(user.spec.hidden);
    assert_eq!(user.spec.args.len(), 2);
    assert!(user.spec.args[0].required);
    assert_eq!(
        user.spec.args[0].complete,
        Some(CommandComplete::Values(vec!["world".into(), "all".into()]))
    );
    assert_eq!(
        user.spec.args[1].complete,
        Some(CommandComplete::Source("files".into()))
    );
    let plugin = registered(&host, "kit:hello");
    assert_eq!(plugin.owner, "plugin:kit");
    assert_eq!(plugin.plugin.as_deref(), Some("kit"));
    assert_eq!(plugin.local, "hello");
    assert!(host.commands().has_function("kit:hello"));
}

#[test]
fn a_spec_is_read_strictly() {
    let host = host();
    let refused = |source: &str, needle: &str| {
        let err = run(&host, source).expect_err(source);
        assert!(
            err.to_string().contains(needle),
            "{source}: {err} does not say {needle}"
        );
    };
    refused(
        r#"rb.commands.register("a", { description = "d", run = function() end, nope = 1 })"#,
        "unknown field `nope`",
    );
    refused(
        r#"rb.commands.register("a", { run = function() end })"#,
        "`description` is required",
    );
    refused(
        r#"rb.commands.register("a", { description = "d" })"#,
        "`run` is required",
    );
    refused(
        r#"rb.commands.register("a", { description = 3, run = function() end })"#,
        "`description` must be a string",
    );
    refused(
        r#"rb.commands.register("Bad Name", { description = "d", run = function() end })"#,
        "not [a-z0-9_.-]{1,64}",
    );
    refused(
        r#"rb.commands.register("a", { description = "d", run = function() end,
             args = { { name = "x", complete = function() end } } })"#,
        "complete as a function is not supported",
    );
    refused(
        r#"rb.commands.register("a", { description = "d", run = function() end,
             args = { { name = "x", complete = "planets" } } })"#,
        "not a source",
    );
    refused(
        r#"rb.commands.register("a", { description = "d", run = function() end,
             args = { { required = true } } })"#,
        "needs a `name`",
    );
    refused(
        r#"rb.commands.register("a", { description = "d", run = function() end, aliases = { "B" } })"#,
        "alias",
    );
    assert!(names(&host).is_empty(), "nothing half-registered");
}

#[test]
fn another_owners_name_alias_and_removal_are_refused() {
    let host = host();
    run(
        &host,
        r#"rb.commands.register("review", { description = "d", aliases = { "r" }, run = function() end })"#,
    )
    .unwrap();
    let err = run(
        &host,
        r#"rb.commands.register("other", { description = "d", aliases = { "r" }, run = function() end })"#,
    )
    .expect_err("alias taken");
    assert!(
        err.to_string()
            .contains("already belongs to command review")
    );

    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("mine", { description = "d", run = function() end })"#,
    )
    .unwrap();
    let err =
        as_plugin(&host, "other", r#"rb.commands.unregister("kit:mine")"#).expect_err("not theirs");
    assert!(err.to_string().contains("belongs to plugin:kit"), "{err}");
    // A plugin names its own command by the short name.
    as_plugin(&host, "kit", r#"rb.commands.unregister("mine")"#).unwrap();
    assert_eq!(names(&host), ["review"]);
    assert!(!host.commands().has_function("kit:mine"));
    // The user's file may remove any.
    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("again", { description = "d", run = function() end })"#,
    )
    .unwrap();
    run(&host, r#"rb.commands.unregister("kit:again")"#).unwrap();
    assert_eq!(names(&host), ["review"]);
}

/// The runtime's `compact`, as `runtime/prompt` registers it.
const RUNTIME_COMPACT: &str =
    r#"rb.commands.register("compact", { description = "d", run = function() end })"#;

/// Tell the VM that plugin `name` is of `origin` (`runtime`, `user`, ...).
fn known(host: &LuaHost, name: &str, origin: &str) {
    rb_lua::plugin_api::PluginApi::of(host.lua()).set_plugins(vec![
        rb_lua::plugin_api::KnownPlugin {
            name: name.to_string(),
            info: serde_json::json!({ "origin": { "kind": origin } }),
            root: rb_lua::PluginRoot::Owned(Default::default()),
            opts: Default::default(),
        },
    ]);
}

/// Register the runtime's `compact` as the runtime's `prompt` component.
fn runtime_compact(host: &LuaHost) -> mlua::Result<()> {
    known(host, "prompt", "runtime");
    as_plugin(host, "prompt", RUNTIME_COMPACT)
}

#[test]
fn disabling_follows_ownership_and_reaches_the_runtimes_commands() {
    let host = host();
    runtime_compact(&host).unwrap();
    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("mine", { description = "d", run = function() end })"#,
    )
    .unwrap();
    as_plugin(&host, "kit", r#"rb.commands.disable("mine")"#).unwrap();
    let err = as_plugin(&host, "kit", r#"rb.commands.disable("compact")"#)
        .expect_err("a plugin cannot switch off the runtime's command");
    assert!(
        err.to_string()
            .contains("belongs to plugin:prompt, not to plugin:kit"),
        "{err}"
    );
    run(&host, r#"rb.commands.disable("compact")"#).unwrap();
    let registry = host.commands().registry.lock().unwrap();
    assert!(registry.is_disabled("kit:mine") && registry.is_disabled("compact"));
}

const PLUGIN_HELLO: &str = r#"rb.commands.register("hello", { description = "d", aliases = { "hi" }, run = function() end })"#;

/// Regression: the user's `rb.commands.disable("hello")` recorded the bare
/// word and succeeded, so a plugin's `kit:hello` stayed listed and runnable.
#[test]
fn the_users_files_disable_a_plugins_command_by_its_short_name() {
    let host = host();
    as_plugin(&host, "kit", PLUGIN_HELLO).unwrap();

    run(&host, r#"rb.commands.disable("hello")"#).unwrap();

    let registry = host.commands().registry.lock().unwrap();
    assert!(registry.is_disabled("kit:hello"));
    assert!(!registry.is_disabled("hello"), "the full name is recorded");
}

#[test]
fn disabling_by_a_full_name_or_twice_works_and_an_alias_stays_an_alias() {
    let host = host();
    runtime_compact(&host).unwrap();
    as_plugin(&host, "kit", PLUGIN_HELLO).unwrap();
    run(&host, r#"rb.commands.disable("kit:hello")"#).unwrap();
    run(&host, r#"rb.commands.disable("kit:hello")"#).unwrap();
    run(&host, r#"rb.commands.disable("compact")"#).unwrap();
    run(&host, r#"rb.commands.disable("compact")"#).unwrap();
    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("go", { description = "d", aliases = { "g" }, run = function() end })"#,
    )
    .unwrap();
    run(&host, r#"rb.commands.disable("g")"#).unwrap();
    let registry = host.commands().registry.lock().unwrap();
    assert!(registry.is_disabled("g") && !registry.is_disabled("kit:go"));
}

#[test]
fn disabling_a_short_name_two_plugins_share_or_nothing_answers_to_is_an_error() {
    let host = host();
    as_plugin(&host, "kit", PLUGIN_HELLO).unwrap();
    as_plugin(
        &host,
        "other",
        r#"rb.commands.register("hello", { description = "d", run = function() end })"#,
    )
    .unwrap();
    let err = run(&host, r#"rb.commands.disable("hello")"#).expect_err("ambiguous");
    assert!(
        err.to_string().contains("hello is ambiguous: use")
            && err.to_string().contains("kit:hello"),
        "{err}"
    );
    // The user's files run before the plugins: a word nothing answers to
    // yet waits for the load, and a typo is said then.
    run(&host, r#"rb.commands.disable("helo")"#).unwrap();
    let late = r#"rb.commands.register("late", { description = "d", run = function() end })"#;
    run(&host, r#"rb.commands.disable("late")"#).unwrap();
    as_plugin(&host, "kit", late).unwrap();
    let problems = host.commands().settle();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].contains("no command answers to \"helo\""),
        "{problems:?}"
    );
    assert!(
        host.commands()
            .registry
            .lock()
            .unwrap()
            .is_disabled("kit:late")
    );
    // A prompt of an MCP server is not offered until the server connects.
    run(&host, r#"rb.commands.disable("docs:summarize")"#).unwrap();
    assert!(
        host.commands()
            .registry
            .lock()
            .unwrap()
            .disabled()
            .eq(["docs:summarize", "kit:late"])
    );
}

#[test]
fn the_users_files_remove_a_plugins_command_by_its_short_name() {
    let host = host();
    as_plugin(&host, "kit", PLUGIN_HELLO).unwrap();
    run(&host, r#"rb.commands.unregister("hello")"#).unwrap();
    assert!(names(&host).is_empty());
    assert!(!host.commands().has_function("kit:hello"));
    run(&host, r#"rb.commands.unregister("hello")"#).expect("nothing to remove is fine");
}

#[test]
fn list_shows_registered_commands_built_ins_and_skills() {
    let host = host();
    let dir = rb_testing::TestDir::new();
    std::fs::create_dir_all(dir.path().join("fun")).unwrap();
    std::fs::write(
        dir.path().join("fun/SKILL.md"),
        "---\nname: fun\ndescription: Be fun\n---\nbody\n",
    )
    .unwrap();
    run(
        &host,
        &format!(
            r#"rb.skills.register_root({:?})
               rb.commands.register("hello", {{ description = "Say hello",
                 args = {{ {{ name = "who", required = true }} }}, run = function() end }})"#,
            dir.path().display().to_string()
        ),
    )
    .unwrap();
    let rows: Table = host
        .lua()
        .load("return rb.commands.list()")
        .eval()
        .expect("list");
    let mut seen = Vec::new();
    for row in rows.sequence_values::<Table>() {
        let row = row.unwrap();
        seen.push((
            row.get::<String>("name").unwrap(),
            row.get::<String>("owner").unwrap(),
        ));
        if row.get::<String>("name").unwrap() == "hello" {
            let args: Table = row.get("args").unwrap();
            let arg: Table = args.get(1).unwrap();
            assert_eq!(arg.get::<String>("name").unwrap(), "who");
            assert!(arg.get::<bool>("required").unwrap());
        }
    }
    assert_eq!(
        seen,
        [
            ("fun".to_string(), "user".to_string()),
            ("hello".to_string(), "user".to_string()),
        ]
    );
}

#[test]
fn skill_roots_take_a_namespace_only_for_their_own_plugin() {
    let host = host();
    let dir = rb_testing::TestDir::new();
    std::fs::create_dir_all(dir.path().join("audit")).unwrap();
    std::fs::write(
        dir.path().join("audit/SKILL.md"),
        "---\nname: audit\ndescription: Audit\n---\nbody\n",
    )
    .unwrap();
    let path = dir.path().display().to_string();
    as_plugin(
        &host,
        "kit",
        &format!(r#"rb.skills.register_root({path:?})"#),
    )
    .unwrap();
    let err = as_plugin(
        &host,
        "kit",
        &format!(r#"rb.skills.register_root({path:?}, {{ namespace = "git" }})"#),
    )
    .expect_err("another plugin's name");
    assert!(
        err.to_string().contains("cannot name skills git:*"),
        "{err}"
    );
    run(
        &host,
        &format!(r#"rb.skills.register_root({path:?}, {{ namespace = "team" }})"#),
    )
    .unwrap();
    let err = run(&host, r#"rb.skills.register_root("relative/dir")"#).expect_err("relative");
    assert!(err.to_string().contains("not absolute"), "{err}");
    let err = run(
        &host,
        &format!(r#"rb.skills.register_root({path:?}, {{ bogus = 1 }})"#),
    )
    .expect_err("unknown option");
    assert!(err.to_string().contains("unknown option"), "{err}");

    let roots = host.skills().registered();
    assert_eq!(roots.len(), 2);
    assert_eq!(roots[0].namespace.as_deref(), Some("kit"));
    assert_eq!(roots[0].owner, "plugin:kit");
    assert_eq!(roots[1].namespace.as_deref(), Some("team"));
    let rows: Table = host
        .lua()
        .load("return rb.skills.list()")
        .eval()
        .expect("list");
    let listed: Vec<(String, String, String)> = rows
        .sequence_values::<Table>()
        .map(|row| {
            let row = row.unwrap();
            (
                row.get("name").unwrap(),
                row.get("owner").unwrap(),
                row.get("root").unwrap(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            (
                "kit:audit".to_string(),
                "plugin:kit".to_string(),
                path.clone()
            ),
            ("team:audit".to_string(), "user".to_string(), path),
        ]
    );
}

struct Ran {
    result: Result<(), String>,
    effects: Vec<Effect>,
}

async fn invoke(host: &Arc<LuaHost>, name: &str, raw: &str, cancel: CancellationToken) -> Ran {
    let (tx, mut rx): (_, UnboundedReceiver<Effect>) = unbounded_channel();
    let command = registered(host, name);
    let args = rb_tools::skills::expansion::split_args(raw);
    let result = host
        .commands()
        .run(RunRequest {
            session_id: "s-1".to_string(),
            command,
            raw: raw.to_string(),
            args,
            origin: CommandOrigin::Headless,
            effects: tx,
            cancel,
        })
        .await;
    let mut effects = Vec::new();
    while let Ok(effect) = rx.try_recv() {
        effects.push(effect);
    }
    Ran { result, effects }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_sees_its_context_and_reports_through_it() {
    let host = Arc::new(host());
    run(
        &host,
        r#"rb.commands.register("probe", {
             description = "d",
             run = function(ctx)
               ctx.reply(table.concat({ ctx.session_id, ctx.name, ctx.origin, ctx.raw,
                 #ctx.args, ctx.args[2], tostring(ctx.cancelled()), rb.session.id() }, "|"))
               ctx.inject({ key = "note", text = "remember", on_compact = "keep" })
               ctx.set_title("A title")
               ctx.submit("do it", { mentions = { "a.txt" } })
             end,
           })"#,
    )
    .unwrap();
    let ran = invoke(
        &host,
        "probe",
        r#"one "two words" three"#,
        CancellationToken::new(),
    )
    .await;
    ran.result.expect("ran");
    let [
        Effect::Reply(reply),
        Effect::Inject(note),
        Effect::SetTitle(title),
        Effect::Submit(submission),
    ] = &ran.effects[..]
    else {
        panic!("unexpected effects: {:?}", ran.effects);
    };
    assert_eq!(
        reply,
        "s-1|probe|headless|one \"two words\" three|3|two words|false|s-1"
    );
    assert_eq!(note.key, "note");
    assert_eq!(note.text, "remember");
    assert_eq!(title, "A title");
    assert_eq!(submission.text, "do it");
    assert_eq!(submission.mentions, ["a.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_runs_as_its_owner_and_can_wait() {
    let host = Arc::new(host());
    as_plugin(
        &host,
        "kit",
        r#"rb.commands.register("slow", {
             description = "d",
             run = function(ctx)
               rb.async.sleep(30)
               rb.commands.disable("slow")
               ctx.reply("woke")
             end,
           })"#,
    )
    .unwrap();
    let ran = invoke(&host, "kit:slow", "", CancellationToken::new()).await;
    ran.result
        .expect("a plugin's command may wait and register as itself");
    assert!(matches!(&ran.effects[..], [Effect::Reply(text)] if text == "woke"));
    assert!(
        host.commands()
            .registry
            .lock()
            .unwrap()
            .is_disabled("kit:slow")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_call_or_a_raised_error_fails_the_run() {
    let host = Arc::new(host());
    run(
        &host,
        r#"
        rb.commands.register("boom", { description = "d", run = function(ctx) ctx.reply("first") error("kaput") end })
        rb.commands.register("twice", { description = "d", run = function(ctx) ctx.submit("a") ctx.submit("b") end })
        rb.commands.register("typo", { description = "d", run = function(ctx) ctx.inject({ key = "k", text = "t", bogus = 1 }) end })
        rb.commands.register("empty", { description = "d", run = function(ctx) ctx.submit("  ") end })
    "#,
    )
    .unwrap();
    let boom = invoke(&host, "boom", "", CancellationToken::new()).await;
    assert!(boom.result.unwrap_err().contains("kaput"));
    assert!(
        matches!(&boom.effects[..], [Effect::Reply(text)] if text == "first"),
        "what it said before it failed was said"
    );
    let twice = invoke(&host, "twice", "", CancellationToken::new()).await;
    assert!(
        twice
            .result
            .unwrap_err()
            .contains("already submitted a turn")
    );
    let typo = invoke(&host, "typo", "", CancellationToken::new()).await;
    assert!(typo.result.unwrap_err().contains("unknown field \"bogus\""));
    let empty = invoke(&host, "empty", "", CancellationToken::new()).await;
    assert!(empty.result.unwrap_err().contains("the text is empty"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_stops_a_command_that_waits() {
    let host = Arc::new(host());
    run(
        &host,
        r#"rb.commands.register("wait", {
             description = "d",
             run = function(ctx)
               ctx.reply("started")
               rb.async.sleep(300000)
               ctx.reply("wait completed")
             end,
           })"#,
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let (effects, mut replies) = unbounded_channel();
    let command = host.commands().run(RunRequest {
        session_id: "s-1".to_string(),
        command: registered(&host, "wait"),
        raw: String::new(),
        args: Vec::new(),
        origin: CommandOrigin::Headless,
        effects,
        cancel: cancel.clone(),
    });
    // The reply proves the command started. The Lua wait outlasts the
    // backstop, so only the runner can end it through cancellation.
    let stop = async {
        assert!(matches!(replies.recv().await, Some(Effect::Reply(text)) if text == "started"));
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        tokio::join!(command, stop)
    })
    .await
    .expect("waiting for command cancellation");
    assert!(result.unwrap_err().contains("cancelled"));
    assert!(replies.try_recv().is_err());
}

/// `ctx.compact` asks for a compaction once the command returns: the focus
/// then the instructions are the summary's words, and a command starts one
/// turn at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_compacts_with_its_words_and_starts_one_turn_at_most() {
    let host = Arc::new(host());
    run(
        &host,
        r#"rb.commands.register("squash", {
             description = "d",
             run = function(ctx)
               ctx.compact({ focus = ctx.raw, instructions = "Keep the plan." })
               local ok, err = pcall(ctx.submit, "and then this")
               ctx.reply(tostring(ok) .. " " .. tostring(err))
             end,
           })
           rb.commands.register("bare", {
             description = "d",
             run = function(ctx) ctx.compact() end,
           })"#,
    )
    .unwrap();
    let ran = invoke(&host, "squash", "the API notes", CancellationToken::new()).await;
    ran.result.expect("ran");
    let [Effect::Compact(words), Effect::Reply(reply)] = &ran.effects[..] else {
        panic!("unexpected effects: {:?}", ran.effects);
    };
    assert_eq!(words.as_deref(), Some("the API notes\n\nKeep the plan."));
    assert!(
        reply.contains("false") && reply.contains("already"),
        "{reply}"
    );
    let ran = invoke(&host, "bare", "", CancellationToken::new()).await;
    assert!(
        matches!(&ran.effects[..], [Effect::Compact(None)]),
        "{:?}",
        ran.effects
    );
}

/// A runtime component's command is the harness's own: a bare name, no
/// short name, and a user's command of the name, registered first, stands.
#[test]
fn a_runtime_components_command_has_a_bare_name_and_the_users_stands() {
    let host = host();
    runtime_compact(&host).unwrap();
    let compact = registered(&host, "compact");
    assert_eq!(
        (compact.plugin, compact.owner.as_str()),
        (None, "plugin:prompt")
    );

    let host = super::commands_tests::host();
    run(
        &host,
        r#"rb.commands.register("compact", { description = "mine", run = function() end })"#,
    )
    .unwrap();
    let err = runtime_compact(&host).expect_err("taken");
    assert!(
        err.to_string().contains("already registered by user"),
        "{err}"
    );
    assert_eq!(registered(&host, "compact").spec.description, "mine");

    // A user's or a project's plugin that only has the component's name is
    // a plugin: its command carries the plugin's name.
    for origin in ["user", "project"] {
        let host = super::commands_tests::host();
        known(&host, "prompt", origin);
        as_plugin(&host, "prompt", RUNTIME_COMPACT).unwrap();
        let entry = registered(&host, "prompt:compact");
        assert_eq!(entry.plugin.as_deref(), Some("prompt"), "{origin}");
        assert!(!crate::commands::catalog::runtime_owned(&entry), "{origin}");
    }
}
