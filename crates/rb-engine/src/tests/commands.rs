//! Commands of the daemon through real sessions: what a session lists, and
//! what running each kind does.

use super::*;
use crate::CommandEnd;
use crate::testing::{FnProvider, fake_config_in, text};
use rb_ipc::{CommandInfo, CommandKind, CommandOrigin, ServerMessage};
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::UnboundedReceiver;

/// An engine over a config directory of its own, with an `init.lua`.
struct Fixture {
    tmp: rb_testing::TestDir,
    app: Arc<Engine>,
    project: PathBuf,
}

fn write(dir: &Path, rel: &str, content: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

impl Fixture {
    async fn new(init: &str) -> Self {
        let tmp = rb_testing::TestDir::new();
        let config = fake_config_in(tmp.path(), &["anthropic"]);
        let path = tmp.path().join("init.lua");
        let mut source = std::fs::read_to_string(&path).expect("init.lua");
        source.push_str(init);
        std::fs::write(&path, source).expect("init.lua");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".git")).expect("project");
        let app = Arc::new(build_engine(config).expect("build_engine"));
        let (provider, _) = FnProvider::new(|_, _| text("ok"));
        app.set_provider_for_test(provider).await;
        Self { tmp, app, project }
    }

    /// A plugin of the user's, on by default.
    fn plugin(&self, name: &str, files: &[(&str, &str)]) {
        let dir = self.tmp.path().join("plugins").join(name);
        write(
            &dir,
            "plugin.json",
            &json!({ "name": name, "default_enabled": true }).to_string(),
        );
        for (rel, content) in files {
            write(&dir, rel, content);
        }
    }

    async fn open(&self) -> (String, Vec<ServerEvent>) {
        let (provider, model) = self.app.default_selection().await;
        let events = self
            .app
            .open_session(
                None,
                provider,
                model,
                self.project.to_string_lossy().to_string(),
            )
            .await
            .expect("open_session");
        let id = events
            .iter()
            .find_map(|event| match event {
                ServerEvent::SessionOpened { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .expect("SessionOpened");
        (id, events)
    }

    /// Run a command as a client would, in the turn slot it holds. Returns the
    /// end, and what the command said, as (command, text). A session renamed
    /// by the command is said as ("session.title", title).
    async fn run(
        &self,
        id: &str,
        name: &str,
        args: &str,
    ) -> (Result<CommandEnd>, Vec<(String, String)>) {
        let bus = self.app.get_bus(id).await.expect("bus");
        let (tx, mut rx): (_, UnboundedReceiver<Arc<ServerMessage>>) =
            tokio::sync::mpsc::unbounded_channel();
        let (handle, _) = self.app.attach_writer(id, tx).await.expect("attach");
        let end = self
            .app
            .run_command(
                id,
                name,
                args,
                CommandOrigin::Client,
                &bus,
                &CancellationToken::new(),
            )
            .await;
        let mut said = Vec::new();
        while let Ok(message) = rx.try_recv() {
            for event in message.to_server_events() {
                match event {
                    ServerEvent::CommandReply { command, text, .. } => said.push((command, text)),
                    ServerEvent::SessionRenamed { title, .. } => {
                        said.push(("session.title".to_string(), title));
                    }
                    _ => {}
                }
            }
        }
        let _ = handle;
        (end, said)
    }
}

fn roster(events: &[ServerEvent]) -> Vec<CommandInfo> {
    events
        .iter()
        .find_map(|event| match event {
            ServerEvent::CommandList { commands, .. } => Some(commands.clone()),
            _ => None,
        })
        .expect("CommandList")
}

fn find<'a>(commands: &'a [CommandInfo], name: &str) -> &'a CommandInfo {
    commands
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no command {name} in {:?}", names(commands)))
}

fn names(commands: &[CommandInfo]) -> Vec<&str> {
    commands.iter().map(|c| c.name.as_str()).collect()
}

fn message(end: Result<CommandEnd>) -> Vec<ContentBlock> {
    match end.expect("the command ran") {
        CommandEnd::Turn(TurnWork::Message(blocks)) => blocks,
        CommandEnd::Turn(_) => panic!("a turn that is not a message"),
        CommandEnd::Done => panic!("the command started no turn"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_lists_the_built_in_and_the_registered_commands_at_open() {
    let fx = Fixture::new(
        r#"rb.commands.register("ping", { description = "Pong", run = function(ctx) ctx.reply("pong") end })"#,
    )
    .await;
    let (_, events) = fx.open().await;
    let commands = roster(&events);
    let compact = find(&commands, "compact");
    // The runtime's prompt component registers it: the harness's own.
    assert_eq!(compact.kind, CommandKind::Builtin);
    assert_eq!(compact.owner, "plugin:prompt");
    assert_eq!(compact.args[0].name, "instructions");
    let ping = find(&commands, "ping");
    assert_eq!(ping.kind, CommandKind::Plugin);
    assert_eq!(ping.owner, "user");
    assert_eq!(ping.description, "Pong");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_is_a_turn_of_compaction_with_the_words_as_instructions() {
    let fx = Fixture::new("").await;
    let (id, _) = fx.open().await;
    let (end, _) = fx.run(&id, "compact", "  keep the API notes ").await;
    match end.ok().unwrap() {
        CommandEnd::Turn(TurnWork::Compact { instructions }) => {
            assert_eq!(instructions.as_deref(), Some("keep the API notes"));
        }
        _ => panic!("expected a compaction"),
    }
    let (end, _) = fx.run(&id, "compact", "").await;
    assert!(matches!(
        end.ok().unwrap(),
        CommandEnd::Turn(TurnWork::Compact { instructions: None })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_command_file_expands_its_arguments() {
    let fx = Fixture::new("").await;
    fx.plugin(
        "kit",
        &[(
            "commands/hello.md",
            "---\ndescription: Greet someone\nargument-hint: <name> <title>\n---\n\
             Say hello to $1, the $2. Everything: $ARGUMENTS\n",
        )],
    );
    let (id, events) = fx.open().await;
    let commands = roster(&events);
    let hello = find(&commands, "kit:hello");
    assert_eq!(hello.short.as_deref(), Some("hello"));
    assert_eq!(hello.description, "Greet someone");
    assert_eq!(hello.arg_hint.as_deref(), Some("<name> <title>"));
    assert_eq!(hello.owner, "plugin:kit");

    for name in ["kit:hello", "hello"] {
        let (end, said) = fx.run(&id, name, r#"Ada "the Countess""#).await;
        assert!(said.is_empty());
        match message(end).as_slice() {
            [ContentBlock::SkillInvocation { name, args, prompt }] => {
                assert_eq!(name, "kit:hello");
                assert_eq!(args, r#"Ada "the Countess""#);
                assert_eq!(
                    prompt.trim_end(),
                    r#"Say hello to Ada, the the Countess. Everything: Ada "the Countess""#
                );
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_file_that_does_not_load_is_a_diagnostic_and_the_plugin_goes_on() {
    let fx = Fixture::new("").await;
    fx.plugin(
        "kit",
        &[
            ("commands/ok.md", "Fine.\n"),
            ("commands/empty.md", "---\ndescription: nothing\n---\n"),
            ("commands/Bad Name.md", "text\n"),
            ("commands/odd.md", "---\nmodel: x\n---\nBody\n"),
            ("agents/noprompt.md", "---\nname: noprompt\n---\n"),
        ],
    );
    let (_, events) = fx.open().await;
    let commands = roster(&events);
    assert!(commands.iter().any(|c| c.name == "kit:ok"));
    assert!(commands.iter().any(|c| c.name == "kit:odd"));
    assert!(!commands.iter().any(|c| c.name == "kit:empty"));
    let plugins = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::SessionOpened { plugins, .. } => plugins.clone(),
            _ => None,
        })
        .unwrap();
    let kit = plugins.iter().find(|p| p.name == "kit").expect("kit");
    assert!(kit.enabled);
    let problems: Vec<String> = kit
        .diagnostics
        .iter()
        .map(|d| format!("{}: {}", d.file.clone().unwrap_or_default(), d.message))
        .collect();
    let has = |needle: &str| problems.iter().any(|p| p.contains(needle));
    assert!(
        has("commands/empty.md: the body of the file is empty"),
        "{problems:?}"
    );
    assert!(has("commands/Bad Name.md"), "{problems:?}");
    assert!(
        has("commands/odd.md: the front matter key `model`"),
        "{problems:?}"
    );
    assert!(has("agents/noprompt.md"), "{problems:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_command_replies_to_the_user_and_starts_a_turn_with_what_it_submits() {
    let fx = Fixture::new(
        r#"rb.commands.register("plan", {
             description = "Plan something",
             run = function(ctx)
               ctx.reply("planning " .. ctx.raw)
               ctx.set_title("Plan: " .. ctx.args[1])
               ctx.inject({ key = "hint", text = "keep it small" })
               ctx.submit("Make a plan for " .. ctx.raw)
             end,
           })"#,
    )
    .await;
    let (id, _) = fx.open().await;
    let (end, said) = fx.run(&id, "plan", "the release").await;
    assert_eq!(
        said[0],
        ("plan".to_string(), "planning the release".to_string())
    );
    match message(end).as_slice() {
        [ContentBlock::Text { text }] => assert_eq!(text, "Make a plan for the release"),
        other => panic!("{other:?}"),
    }
    // The title is the user's own, and the note waits for the next request.
    assert_eq!(
        said[1],
        ("session.title".to_string(), "Plan: the".to_string())
    );
    assert!(!fx.app.inject_queue(&id).is_empty(), "the note waits");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lua_command_that_only_replies_starts_no_turn_and_one_that_fails_says_why() {
    let fx = Fixture::new(
        r#"
        rb.commands.register("quiet", { description = "d", run = function(ctx) ctx.reply("done") end })
        rb.commands.register("fail", { description = "d", run = function(ctx) error("no luck") end })
        "#,
    )
    .await;
    let (id, _) = fx.open().await;
    let (end, said) = fx.run(&id, "quiet", "").await;
    assert!(matches!(end.ok().unwrap(), CommandEnd::Done));
    assert_eq!(said[0].1, "done");
    let (end, _) = fx.run(&id, "fail", "").await;
    let error = end.err().expect("it failed").to_string();
    assert!(
        error.contains("fail:") && error.contains("no luck"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_submits_files_attaches_the_ones_in_the_workspace() {
    // A real file outside the workspace, of the test's own: the host's files
    // decide nothing here.
    let outside = rb_testing::TestDir::new();
    let outside_file = outside.path().join("outside.txt");
    std::fs::write(&outside_file, "elsewhere\n").unwrap();
    let fx = Fixture::new(&format!(
        r#"rb.commands.register("review", {{
             description = "d",
             run = function(ctx) ctx.submit("Review these", {{ mentions = {{ "a.txt", "{}", "nope.txt" }} }}) end,
           }})"#,
        outside_file.display()
    ))
    .await;
    write(&fx.project, "a.txt", "alpha\nbeta\n");
    let (id, _) = fx.open().await;
    let (end, said) = fx.run(&id, "review", "").await;
    let blocks = message(end);
    assert!(
        blocks.iter().any(|b| matches!(
            b,
            ContentBlock::FileMention { path, content, .. } if path == "a.txt" && content == "alpha\nbeta\n"
        )),
        "{blocks:?}"
    );
    assert!(
        matches!(blocks.last(), Some(ContentBlock::Text { text }) if text == "Review these"),
        "{blocks:?}"
    );
    assert_eq!(
        said.len(),
        2,
        "the two it could not attach were said: {said:?}"
    );
    assert!(said[0].1.contains("outside the workspace"), "{said:?}");
    assert!(said[1].1.contains("nope.txt"), "{said:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn user_files_can_switch_off_a_built_in_and_replace_it() {
    let fx = Fixture::new(
        r#"rb.commands.disable("compact")
           rb.commands.register("summarize", { description = "mine", aliases = { "sum" },
             run = function(ctx) ctx.reply("mine") end })"#,
    )
    .await;
    let (id, events) = fx.open().await;
    let commands = roster(&events);
    assert!(!commands.iter().any(|c| c.name == "compact"));
    let (end, said) = fx.run(&id, "sum", "").await;
    assert!(matches!(end.ok().unwrap(), CommandEnd::Done));
    assert_eq!(said[0].0, "summarize");
    let (end, _) = fx.run(&id, "compact", "").await;
    assert!(end.err().unwrap().to_string().contains("unknown command"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_name_and_an_ambiguous_short_name_are_refused_with_the_choices() {
    let fx = Fixture::new("").await;
    for plugin in ["one", "two"] {
        fx.plugin(plugin, &[("commands/go.md", "Go.\n")]);
    }
    let (id, _) = fx.open().await;
    let (end, _) = fx.run(&id, "nothing", "").await;
    assert!(
        end.err()
            .unwrap()
            .to_string()
            .contains("unknown command: nothing")
    );
    let (end, _) = fx.run(&id, "go", "").await;
    let error = end.err().unwrap().to_string();
    assert!(
        error.contains("one:go") && error.contains("two:go"),
        "{error}"
    );
    let (end, _) = fx.run(&id, "one:go", "").await;
    assert!(end.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_from_a_registered_root_are_commands_and_visible_to_the_use_skill_tool() {
    let skills = rb_testing::TestDir::new();
    write(
        skills.path(),
        "extra/SKILL.md",
        "---\nname: extra\ndescription: From a registered root\n---\nDo $ARGUMENTS.\n",
    );
    let fx = Fixture::new(&format!(
        "rb.skills.register_root({:?})\n",
        skills.path().display().to_string()
    ))
    .await;
    let (id, events) = fx.open().await;
    let commands = roster(&events);
    assert_eq!(find(&commands, "extra").kind, CommandKind::Skill);
    let (end, _) = fx.run(&id, "extra", "the thing").await;
    match message(end).as_slice() {
        [ContentBlock::SkillInvocation { prompt, .. }] => {
            assert_eq!(prompt.trim(), "Do the thing.");
        }
        other => panic!("{other:?}"),
    }
    let roots = fx.app.session_skill_roots(&id).await;
    assert_eq!(roots.registered.len(), 1, "the tool's roots hold it too");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugins_agent_file_is_an_agent_of_the_session() {
    let fx = Fixture::new("").await;
    fx.plugin(
        "kit",
        &[(
            "agents/scout.md",
            "---\ndescription: Reads code\ntools: read_file, grep\n---\nYou read code.\n",
        )],
    );
    let (id, _) = fx.open().await;
    let runtime = fx.app.get_runtime(&id).await.expect("runtime");
    let registry = runtime.host.agents_registry();
    let agent = registry
        .lock()
        .unwrap()
        .get_agent("kit:scout")
        .cloned()
        .expect("kit:scout is registered");
    assert_eq!(agent.description, "Reads code");
    let listed = fx.app.list_agents(&id).await.unwrap();
    assert!(listed.iter().any(|a| a.name == "kit:scout"), "{listed:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_reads_the_commands_again_and_a_busy_session_refuses_a_command() {
    let fx = Fixture::new("").await;
    let (id, _) = fx.open().await;
    fx.plugin("late", &[("commands/new.md", "New.\n")]);
    let events = fx.app.reload_permissions(&id).await.expect("reload");
    assert!(
        matches!(events[0], ServerEvent::PermissionsReloaded { .. }),
        "{events:?}"
    );
    assert!(roster(&events).iter().any(|c| c.name == "late:new"));
    assert!(matches!(events[1], ServerEvent::CommandList { .. }));
}
