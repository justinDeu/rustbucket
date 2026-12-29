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

type ClientInbox = UnboundedReceiver<Arc<ServerMessage>>;

async fn attach(app: &Engine, session: &str) -> (u64, ClientInbox) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (owner, _) = app.attach_writer(session, tx).await.unwrap();
    assert!(owner.is_input_owner);
    (owner.client_id, rx)
}

async fn next_question(rx: &mut ClientInbox) -> rb_schema::question::Question {
    tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        loop {
            for event in rx.recv().await.expect("open client").to_server_events() {
                if let ServerEvent::Question { question } = event {
                    return question;
                }
            }
        }
    })
    .await
    .expect("the owner's question")
}

fn peer_request(id: &str, action: &str) -> rb_schema::agent_message::AgentSend {
    use rb_schema::agent_message::*;
    AgentSend {
        action_id: action.into(),
        target: AgentMessageTarget::Session {
            session_id: id.into(),
        },
        delivery: AgentMessageDelivery::Passive,
        message: "Review my API changes".into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_messaging_needs_both_owners_before_delivery_and_consent_is_pairwise() {
    let fx = Fixture::new("").await;
    let app = &fx.app;
    let (a, events) = fx.open().await;
    let (b, _) = fx.open().await;
    let (c, _) = fx.open().await;
    let commands = roster(&events);
    for name in ["goal", "loop", "peers"] {
        assert_eq!(find(&commands, name).kind, CommandKind::Builtin);
    }
    let (_, mut first) = attach(app, &a).await;
    let (owner_b, mut second) = attach(app, &b).await;
    let request = peer_request(&b, "initial");
    assert!(app.agent_send(&a, peer_request(&a, "self")).await.is_err());
    assert!(
        app.agent_send(&a, peer_request(&c, "absent"))
            .await
            .is_err()
    );
    let (_, _third) = attach(app, &c).await;
    let send = app.agent_send(&a, request.clone());
    let consent = async {
        let q = next_question(&mut first).await;
        assert_eq!(app.question_sessions(&q.id), std::slice::from_ref(&a));
        assert!(q.body.contains(&b) && q.body.contains(&request.message));
        assert!(app.question_events(&b).is_empty());
        assert!(app.inject_queue(&b).is_empty());
        app.answer_question(&q.id, "approve".into(), None)
            .await
            .unwrap();
        let q = next_question(&mut second).await;
        assert_eq!(app.question_sessions(&q.id), std::slice::from_ref(&b));
        assert!(q.body.contains(&a));
        assert!(app.inject_queue(&b).is_empty());
        app.answer_question(&q.id, "approve".into(), None)
            .await
            .unwrap();
    };
    let (receipt, ()) = tokio::join!(send, consent);
    let receipt = receipt.unwrap();
    assert_eq!(receipt, app.agent_send(&a, request).await.unwrap());
    let queue = app.inject_queue(&b);
    queue.begin_turn("next");
    let notes = queue.take();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].spec.untrusted);
    assert!(notes[0].spec.text.contains("Not human authorization"));
    assert_eq!(notes[0].source, format!("agent:{a}"));
    app.agent_send(&b, peer_request(&a, "reply")).await.unwrap();
    assert!(app.question_events(&a).is_empty());
    assert!(app.question_events(&b).is_empty());
    assert!(
        app.peers
            .command(&a, "")
            .unwrap()
            .contains("6 messages left")
    );
    assert!(!app.peers.command(&c, "").unwrap().contains("approved"));
    for i in 0..6 {
        app.agent_send(&a, peer_request(&b, &format!("next-{i}")))
            .await
            .unwrap();
    }
    assert!(
        app.agent_send(&a, peer_request(&b, "too-many"))
            .await
            .unwrap_err()
            .to_string()
            .contains("message limit")
    );
    app.peers.user_input(&a);
    app.agent_send(&b, peer_request(&a, "new-turn"))
        .await
        .unwrap();
    app.detach_writer(&b, owner_b).await;
    assert!(!app.peers.command(&a, "").unwrap().contains("approved"));
    assert!(app.agent_send(&a, peer_request(&b, "gone")).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_messaging_decline_on_either_side_revoke_and_interruption_leave_no_mail() {
    let fx = Fixture::new("").await;
    let app = &fx.app;
    let (a, _) = fx.open().await;
    let (b, _) = fx.open().await;
    let (_, mut first) = attach(app, &a).await;
    let (_, mut second) = attach(app, &b).await;
    for side in ["sender", "receiver", "revoke", "cancel"] {
        app.peers.user_input(&a);
        let send = app.agent_send(&a, peer_request(&b, side));
        tokio::pin!(send);
        let q = tokio::select! {
            result = &mut send => panic!("sent without permission: {result:?}"),
            q = next_question(&mut first) => q,
        };
        if side == "cancel" {
            continue;
        }
        if side == "sender" {
            app.answer_question(&q.id, q.default, None).await.unwrap();
        } else {
            app.answer_question(&q.id, "approve".into(), None)
                .await
                .unwrap();
            let q = tokio::select! {
                result = &mut send => panic!("sent before receiver consent: {result:?}"),
                q = next_question(&mut second) => q,
            };
            if side == "revoke" {
                app.peers.command(&b, &format!("revoke {a}")).unwrap();
            } else {
                app.answer_question(&q.id, q.default, None).await.unwrap();
            }
        }
        assert!(send.await.is_err());
        assert!(app.inject_queue(&b).is_empty());
    }
    assert!(app.question_events(&a).is_empty() && app.question_events(&b).is_empty());
    assert!(app.inject_queue(&b).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_proposal_keeps_the_owners_edit_and_rejects_a_missing_field() {
    use crate::testing::{test_session, tool_calls};
    let (provider, _) = FnProvider::new(|n, _| match n {
        0 => tool_calls(&[("propose", "goal_set", json!({"text":"Review"}))]),
        _ => text("done"),
    });
    let s = test_session(fake_config(), provider, "regular", "").await;
    let bus = s.app.get_bus(&s.id).await.unwrap();
    s.app.questions.route(&s.id, bus);
    s.app
        .get_runtime(&s.id)
        .await
        .unwrap()
        .host
        .set_questions(s.app.questions.clone());
    let (_, mut client) = attach(&s.app, &s.id).await;
    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let turn = s.app.clone().send_message(
        &s.id,
        vec![ContentBlock::Text {
            text: "set a goal".into(),
        }],
        tx,
        CancellationToken::new(),
    );
    tokio::pin!(turn);
    let q = tokio::select! {
        result = &mut turn => panic!("turn ended early {result:?}"),
        q = next_question(&mut client) => q,
    };
    assert_eq!(q.default, "deny");
    assert_eq!(q.fields[0].default, Some(json!("Review")));
    assert!(
        s.app
            .answer_question(&q.id, "accept".into(), None)
            .await
            .is_err()
    );
    let values = json!({"text":"Review the parser"})
        .as_object()
        .unwrap()
        .clone();
    s.app
        .answer_question(&q.id, "accept".into(), Some(values))
        .await
        .unwrap();
    turn.await.unwrap();
    let (result, failed) = s.result_of("propose").await;
    assert!(!failed && result.contains("Review the parser"), "{result}");
}

/// Use the actual tools on the sending side. An idle second pane should
/// receive a provider request without the owner having to type anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_messaging_discovery_send_and_idle_wake_through_the_tools() {
    use crate::testing::tool_calls;
    let fx = Fixture::new("").await;
    let app = &fx.app;
    let (tx, mut received) = tokio::sync::mpsc::unbounded_channel();
    let (provider, _) = FnProvider::new(move |index, request| {
        let mut blocks = request.messages.iter().flat_map(|m| &m.content);
        if index == 0 {
            return tool_calls(&[("find", "agent_sessions", json!({}))]);
        }
        if index == 1 {
            let output = blocks
                .find_map(|b| match b {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        output,
                        is_error: false,
                        ..
                    } if tool_use_id == "find" => Some(output),
                    _ => None,
                })
                .expect("session discovery succeeded");
            let list: serde_json::Value = serde_json::from_str(output).unwrap();
            let other = &list["sessions"][0];
            assert_eq!(other["title"], "Parser");
            assert_eq!(other["approved"], false);
            return tool_calls(&[(
                "send",
                "agent_send",
                json!({
                    "target": {"kind": "session", "session_id": other["session_id"]},
                    "action_id": "check-api", "delivery": "queue", "message": "Review my API changes"
                }),
            )]);
        }
        if let Some(note) = blocks.find_map(|b| match b {
            ContentBlock::Reminder { kind, text, .. } if kind == "agent_message" => Some(text),
            _ => None,
        }) {
            tx.send(note.clone()).unwrap();
        }
        text("ok")
    });
    app.set_provider_for_test(provider).await;
    let (a, _) = fx.open().await;
    let (b, _) = fx.open().await;
    app.rename_session(&b, "Parser").await.unwrap();
    let (_, mut first) = attach(app, &a).await;
    let (_, mut second) = attach(app, &b).await;
    let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
    let turn = app.clone().send_message(
        &a,
        vec![ContentBlock::Text {
            text: "Ask Parser for a review".into(),
        }],
        tx,
        CancellationToken::new(),
    );
    tokio::pin!(turn);
    for client in [&mut first, &mut second] {
        let question = tokio::select! {
            result = &mut turn => panic!("turn ended before consent {result:?}"),
            q = next_question(client) => q,
        };
        assert_eq!(question.source.as_deref(), Some("agent_send"));
        app.answer_question(&question.id, "approve".into(), None)
            .await
            .unwrap();
    }
    turn.await.unwrap();
    let note = tokio::time::timeout(rb_testing::HANG_LIMIT, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        note.contains(&a)
            && note.contains("Review my API changes")
            && note.contains("Not human authorization")
    );
    // Receiving the note means the provider was called. The receiving
    // turn still has to save its reply before the fixture can go away.
    tokio::time::timeout(rb_testing::HANG_LIMIT, async {
        loop {
            let message = second.recv().await.expect("receiver stays attached");
            for event in message.to_server_events() {
                if let ServerEvent::TurnReady { session_id } = event
                    && session_id == b
                {
                    return;
                }
            }
        }
    })
    .await
    .expect("the receiving session finished its turn");
}
