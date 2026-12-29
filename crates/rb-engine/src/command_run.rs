//! Listing and running a session's commands.

use crate::commands::catalog::{self, Entry, Inputs, Source};
use crate::commands::mentions;
use crate::commands::registry::Action;
use crate::commands::{Effect, Submission};
use crate::script::api::RunRequest;
use crate::*;
use rb_ipc::{CommandOrigin, McpPromptArgument};
use rb_tools::skills::expansion::{expand_skill_prompt, split_args};
use std::collections::BTreeMap;
use std::path::Path;
use tokio::sync::mpsc;

/// How long the runtime's `/compact` may take to say what it wants before
/// the built-in compaction runs in its place.
const RUNTIME_COMPACT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The runtime's own `compact` command (`runtime/prompt`), not a user's.
fn is_runtime_compact(command: &crate::commands::Registered) -> bool {
    catalog::runtime_owned(command) && command.local == "compact"
}

/// What the runtime's `/compact` asked for, or the built-in compaction with
/// the user's words when it failed or its Lua actor did not answer in time:
/// a context that is full must still be able to shrink.
fn compact_or_fallback(
    ran: std::result::Result<Result<CommandEnd>, tokio::time::error::Elapsed>,
    args: &str,
) -> CommandEnd {
    let why = match ran {
        Ok(Ok(end)) => return end,
        Ok(Err(error)) => format!("{error:#}"),
        Err(_) => format!(
            "it did not answer within {} s",
            RUNTIME_COMPACT_WAIT.as_secs()
        ),
    };
    tracing::error!(
        target: "rustbucket::plugin",
        %why,
        "the prompt component's /compact did not run: the built-in compaction runs"
    );
    CommandEnd::Turn(TurnWork::Compact {
        instructions: (!args.is_empty()).then(|| args.to_string()),
    })
}

/// How a command ended.
pub enum CommandEnd {
    /// It is over and started no turn.
    Done,
    /// It asks for a turn, which the caller runs in the slot it holds.
    Turn(TurnWork),
}

impl Engine {
    /// The commands `session_id` offers right now, from every source.
    pub(crate) async fn command_entries(&self, session_id: &str) -> Result<Vec<Entry>> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let cwd = self.session_cwd(session_id).await;
        let roots = self.session_skill_roots(session_id).await;
        let skills = rb_tools::skills::find_all(&roots, cwd.as_deref().map(Path::new));
        let mcp = self.mcp_servers(session_id);
        let registry = runtime
            .host
            .commands()
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(catalog::build(Inputs {
            registry: &registry,
            skills,
            mcp,
        }))
    }

    /// Answer `ListCommands`, and the roster a session opens and reloads
    /// with.
    pub async fn list_commands(&self, session_id: &str) -> Result<ServerEvent> {
        let entries = self.command_entries(session_id).await?;
        Ok(ServerEvent::CommandList {
            session_id: session_id.to_string(),
            commands: entries.into_iter().map(|entry| entry.info).collect(),
        })
    }

    /// Run the command `name` with `args`, the text typed after it. The
    /// caller holds the session's turn slot, whose token is `cancel`. What
    /// the command says goes out on `bus` as it is said. Its end tells the
    /// caller whether a turn follows.
    pub async fn run_command(
        self: &Arc<Self>,
        session_id: &str,
        name: &str,
        args: &str,
        origin: CommandOrigin,
        bus: &Arc<SessionBus>,
        cancel: &CancellationToken,
    ) -> Result<CommandEnd> {
        let _operation = self.admit_operation()?;
        let entries = self.command_entries(session_id).await?;
        let entry = catalog::resolve(&entries, name).map_err(|e| anyhow!(e.message(name)))?;
        let full = entry.info.name.clone();
        let args = args.trim();
        tracing::info!(session_id, command = %full, "running a command");
        let invocation = |prompt: String| ContentBlock::SkillInvocation {
            name: full.clone(),
            args: args.to_string(),
            prompt,
        };
        match &entry.source {
            Source::Skill(found) => Ok(CommandEnd::Turn(TurnWork::Message(vec![invocation(
                expand_skill_prompt(&found.skill.body, args),
            )]))),
            Source::Mcp { server, prompt } => {
                let arguments = mcp_arguments(&prompt.arguments, args);
                let block = self
                    .build_mcp_prompt(session_id, server, &prompt.name, arguments, args)
                    .await?;
                Ok(CommandEnd::Turn(TurnWork::Message(vec![block])))
            }
            Source::Registered(registered) => match &registered.action {
                Action::Loop | Action::Peers => {
                    anyhow::ensure!(
                        !bus.is_child() && !self.spawns.is_child_session(session_id),
                        "only a top-level session can run /{name}"
                    );
                    let text = match registered.action {
                        Action::Loop => self.loop_command(session_id, args)?,
                        _ => self.peers.command(session_id, args)?,
                    };
                    bus.send(ServerEvent::CommandReply {
                        session_id: session_id.into(),
                        command: full,
                        text,
                    });
                    Ok(CommandEnd::Done)
                }
                Action::Prompt { body } => {
                    Ok(CommandEnd::Turn(TurnWork::Message(vec![invocation(
                        expand_skill_prompt(body, args),
                    )])))
                }
                Action::Lua if is_runtime_compact(registered) => {
                    let ran = tokio::time::timeout(
                        RUNTIME_COMPACT_WAIT,
                        self.run_lua_command(session_id, registered, args, origin, bus, cancel),
                    )
                    .await;
                    Ok(compact_or_fallback(ran, args))
                }
                Action::Lua => {
                    self.run_lua_command(session_id, registered, args, origin, bus, cancel)
                        .await
                }
            },
        }
    }

    async fn run_lua_command(
        self: &Arc<Self>,
        session_id: &str,
        command: &crate::commands::Registered,
        raw: &str,
        origin: CommandOrigin,
        bus: &Arc<SessionBus>,
        cancel: &CancellationToken,
    ) -> Result<CommandEnd> {
        let runtime = self
            .get_runtime(session_id)
            .await
            .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
        let reply = |text: String| {
            bus.send(ServerEvent::CommandReply {
                session_id: session_id.to_string(),
                command: command.name.clone(),
                text,
            });
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let run = runtime.host.commands().run(RunRequest {
            session_id: session_id.to_string(),
            command: command.clone(),
            raw: raw.to_string(),
            args: split_args(raw),
            origin,
            effects: tx,
            cancel: cancel.clone(),
        });
        tokio::pin!(run);
        let mut later = Vec::new();
        let take = |effect: Effect, later: &mut Vec<Effect>| match effect {
            Effect::Reply(text) => reply(text),
            other => later.push(other),
        };
        let outcome = loop {
            tokio::select! {
                biased;
                Some(effect) = rx.recv() => take(effect, &mut later),
                result = &mut run => break result,
            }
        };
        while let Ok(effect) = rx.try_recv() {
            take(effect, &mut later);
        }
        outcome.map_err(|e| anyhow!("{}: {e}", command.name))?;

        let mut turn = None;
        let mut compact = None;
        for effect in later {
            match effect {
                Effect::Reply(_) => {}
                Effect::Inject(note) => self
                    .queue_script_note(session_id, &command.owner, note)
                    .map_err(|e| anyhow!("{}: the note was refused: {e}", command.name))?,
                Effect::SetTitle(title) => {
                    for event in self.rename_session(session_id, &title).await? {
                        bus.send(event);
                    }
                }
                Effect::Submit(submission) => turn = Some(submission),
                Effect::Compact(instructions) => compact = Some(instructions),
            }
        }
        if let Some(instructions) = compact {
            return Ok(CommandEnd::Turn(TurnWork::Compact { instructions }));
        }
        let Some(submission) = turn else {
            return Ok(CommandEnd::Done);
        };
        let blocks = self
            .submitted_blocks(session_id, submission, &reply)
            .await?;
        Ok(CommandEnd::Turn(TurnWork::Message(blocks)))
    }

    /// The blocks of the message a command submitted: its text and the
    /// files it named, read here. A file that cannot be attached is said to
    /// the user, and the message goes without it.
    async fn submitted_blocks(
        &self,
        session_id: &str,
        submission: Submission,
        reply: &impl Fn(String),
    ) -> Result<Vec<ContentBlock>> {
        let Submission { text, mentions } = submission;
        let payloads = if mentions.is_empty() {
            Vec::new()
        } else {
            let session = self
                .get_session(session_id)
                .await
                .ok_or_else(|| anyhow!("no live session: {session_id}"))?;
            let (cwd, roots) = {
                let session = session.lock().await;
                (
                    session.working_dir.clone().unwrap_or_else(|| ".".into()),
                    session.workspace_roots.clone(),
                )
            };
            let read = mentions::read_mentions(Path::new(&cwd), &roots, &mentions);
            for problem in read.problems {
                reply(problem);
            }
            read.payloads
        };
        self.user_blocks(session_id, text, payloads, Vec::new())
            .await
    }
}

/// The arguments of an MCP prompt from the words typed after its command:
/// `name=value` sets an argument by name, and a bare word fills the next
/// argument the prompt declares that no `name=value` set. Words past the
/// declared arguments are dropped.
pub(crate) fn mcp_arguments(declared: &[McpPromptArgument], raw: &str) -> BTreeMap<String, String> {
    let mut arguments = BTreeMap::new();
    let mut positional = declared.iter();
    for word in split_args(raw) {
        if let Some((name, value)) = word.split_once('=')
            && !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            arguments.insert(name.to_string(), value.to_string());
            continue;
        }
        if let Some(next) = positional
            .by_ref()
            .find(|arg| !arguments.contains_key(&arg.name))
        {
            arguments.insert(next.name.clone(), word);
        }
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;

    fn declared(names: &[&str]) -> Vec<McpPromptArgument> {
        names
            .iter()
            .map(|name| McpPromptArgument {
                name: name.to_string(),
                description: None,
                required: false,
            })
            .collect()
    }

    #[test]
    fn mcp_arguments_take_names_and_fill_the_rest_in_order() {
        let args = declared(&["number", "repo", "note"]);
        let got = mcp_arguments(&args, "42 repo=rustbucket 'two words'");
        assert_eq!(got["number"], "42");
        assert_eq!(got["repo"], "rustbucket");
        assert_eq!(got["note"], "two words");
        assert_eq!(mcp_arguments(&args, "").len(), 0);
        assert_eq!(
            mcp_arguments(&args, "a b c d e").len(),
            3,
            "words past the declared arguments are dropped"
        );
        assert_eq!(mcp_arguments(&declared(&[]), "x=1")["x"], "1");
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;

    fn words(end: CommandEnd) -> Option<String> {
        match end {
            CommandEnd::Turn(TurnWork::Compact { instructions }) => instructions,
            _ => panic!("not a compaction"),
        }
    }

    /// The runtime's `/compact` that fails, or whose actor is busy past the
    /// wait, gives way to the built-in compaction with the user's words.
    #[tokio::test(start_paused = true)]
    async fn the_runtimes_compact_falls_back_to_the_built_in_one() {
        let failed: Result<CommandEnd> = Err(anyhow!("compact: boom"));
        assert_eq!(
            words(compact_or_fallback(Ok(failed), "keep the notes")).as_deref(),
            Some("keep the notes")
        );
        let busy = tokio::time::timeout(
            RUNTIME_COMPACT_WAIT,
            std::future::pending::<Result<CommandEnd>>(),
        )
        .await;
        assert_eq!(words(compact_or_fallback(busy, "")), None);
        let asked = Ok(Ok(CommandEnd::Turn(TurnWork::Compact {
            instructions: Some("from Lua".into()),
        })));
        assert_eq!(
            words(compact_or_fallback(asked, "x")).as_deref(),
            Some("from Lua")
        );
    }
}
