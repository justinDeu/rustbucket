//! `rb.commands` (`lua-api.md` 7): commands that run in the daemon.
//!
//! A command is a Lua function the VM keeps under the command's full name,
//! and an entry in the session's command registry that says how it is
//! listed. `RunCommand` finds the entry, and [`CommandsApi::run`] calls the
//! function as a callback on the VM's actor with a `ctx` whose functions
//! report back through a channel: what the command says (`reply`) reaches
//! the user at once, and what it asks the session to do (`submit`, `inject`,
//! `set_title`) waits until the command has returned without an error.

use super::skills::{SkillsApi, registering_owner};
use crate::commands::catalog::{self, Inputs};
use crate::commands::registry::{
    Action, ArgSpec, CommandRegistry, CommandSpec, NAMED_SOURCES, Registered, SharedRegistry,
    full_name,
};
use crate::commands::{Effect, Submission};
use crate::plugins::valid_name_part;
use crate::script::actor::ActorLink;
use mlua::{Function, Lua, MultiValue, Table, Value};
use rb_lua::actor::{CallError, Callback};
use rb_lua::attribution::{Owner, Root};
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_lua::{CallbackTable, json};
use rb_schema::hook::NoteSpec;
use rb_schema::ipc::{CommandComplete, CommandOrigin};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

/// How long one command may run. A command waits on processes and timers, so
/// the limit is wall time and long. What the VM's watchdog bounds is each
/// stretch between two waits.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(600);

/// What `rb.commands` shares with the host.
#[derive(Clone)]
pub struct CommandsApi {
    pub registry: SharedRegistry,
    callbacks: Arc<Mutex<CallbackTable>>,
    actor: ActorLink,
    /// The CPU budget of one resume, shared with the hooks so a test that
    /// shortens one shortens both.
    budget_ms: Arc<AtomicU64>,
    skills: SkillsApi,
    /// `rb.commands.disable` calls of the user's and the project's files
    /// that named a word nothing answered to yet, with who made them. The
    /// files run before the plugins, the runtime's among them, so the name
    /// is resolved again once the load is done ([`settle`](Self::settle)).
    deferred: Arc<Mutex<Vec<(String, Owner)>>>,
}

/// One run of a Lua command.
pub struct RunRequest {
    pub session_id: String,
    pub command: Registered,
    /// The text after the command name.
    pub raw: String,
    pub args: Vec<String>,
    pub origin: CommandOrigin,
    pub effects: UnboundedSender<Effect>,
    pub cancel: CancellationToken,
}

impl CommandsApi {
    pub fn new(actor: ActorLink, budget_ms: Arc<AtomicU64>, skills: SkillsApi) -> Self {
        Self {
            registry: Arc::new(Mutex::new(CommandRegistry::default())),
            callbacks: Arc::new(Mutex::new(CallbackTable::new())),
            actor,
            budget_ms,
            skills,
            deferred: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Resolve the deferred `rb.commands.disable` calls now that every
    /// plugin registered: each switches off the command it names, and a word
    /// nothing answers to still comes back as a message.
    pub fn settle(&self) -> Vec<String> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .daemon_commands();
        let deferred =
            std::mem::take(&mut *self.deferred.lock().unwrap_or_else(|e| e.into_inner()));
        let mut problems = Vec::new();
        for (name, owner) in deferred {
            const FN: &str = "rb.commands.disable";
            let result = match meant_name(self, &owner, &name, FN) {
                Ok(Some(full)) => self
                    .registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .disable(&full, &owner.key())
                    .map_err(|e| format!("{FN}: {e}")),
                Ok(None) => Err(format!(
                    "{FN}: no command answers to {name:?}, so nothing is switched off. Use a full \
                     name, a short name that one plugin's command has, or an alias"
                )),
                Err(error) => Err(error.to_string()),
            };
            if let Err(message) = result {
                problems.push(message);
            }
        }
        problems
    }

    /// Call the Lua function of `request.command`. Dropping the future
    /// cancels the command.
    pub fn run(
        &self,
        request: RunRequest,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static + use<> {
        let RunRequest {
            session_id,
            command,
            raw,
            args,
            origin,
            effects,
            cancel,
        } = request;
        let budget = Duration::from_millis(self.budget_ms.load(Ordering::Relaxed));
        let spec = Callback {
            label: format!("command {}", command.name),
            root: Root::new(
                Owner::from_key(&command.owner),
                format!("command {}", command.name),
            ),
            session: Some(session_id.clone()),
            budget,
            exceeded: "command budget exceeded",
            user_started: true,
        };
        let token = self.actor.scopes().callback_token(Some(&session_id), false);
        let callbacks = self.callbacks.clone();
        let name = command.name.clone();
        let ctx_cancel = cancel.clone();
        let call = self.actor.call(
            spec,
            token.clone(),
            COMMAND_TIMEOUT,
            move |lua| {
                let function = callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .function(lua, &name)?
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError(format!("command {name} has no function"))
                    })?;
                let ctx = context(
                    lua,
                    &session_id,
                    &name,
                    &raw,
                    &args,
                    origin,
                    effects,
                    ctx_cancel,
                )?;
                Ok((function, MultiValue::from_vec(vec![Value::Table(ctx)])))
            },
            |_, _| Ok(()),
        );
        async move {
            tokio::select! {
                result = call => result.map_err(|error| match error {
                    CallError::Cancelled => "the command was cancelled".to_string(),
                    other => other.to_string(),
                }),
                // Dropping `call` cancels the callback at its next wait.
                () = cancel.cancelled() => {
                    token.cancel();
                    Err("the command was cancelled".to_string())
                }
            }
        }
    }

    /// The commands a Lua script can see: the registered ones, the built-ins
    /// and the skills. The MCP prompts of the session are the engine's.
    fn visible(&self) -> Vec<catalog::Entry> {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        catalog::build(Inputs {
            registry: &registry,
            skills: self.skills.found(),
            mcp: Vec::new(),
        })
    }

    /// The Lua function of command `name`, kept for tests.
    #[cfg(test)]
    pub fn has_function(&self, name: &str) -> bool {
        self.callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(name)
    }

    /// Register a command a plugin file declared, with no Lua function.
    pub fn register_prompt(&self, entry: Registered) -> Result<(), String> {
        debug_assert!(matches!(entry.action, Action::Prompt { .. }));
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(entry)
            .map_err(|e| e.to_string())
    }
}

#[allow(clippy::too_many_arguments)]
fn context(
    lua: &Lua,
    session_id: &str,
    name: &str,
    raw: &str,
    args: &[String],
    origin: CommandOrigin,
    effects: UnboundedSender<Effect>,
    cancel: CancellationToken,
) -> mlua::Result<Table> {
    let ctx = lua.create_table()?;
    ctx.set("session_id", session_id)?;
    ctx.set("name", name)?;
    ctx.set("raw", raw)?;
    ctx.set(
        "args",
        lua.create_sequence_from(args.iter().map(String::as_str))?,
    )?;
    ctx.set(
        "origin",
        match origin {
            CommandOrigin::Tui => "tui",
            CommandOrigin::Headless => "headless",
            CommandOrigin::Client => "client",
        },
    )?;

    let tx = effects.clone();
    ctx.set(
        "reply",
        lua.create_function(move |_, text: String| {
            let _ = tx.send(Effect::Reply(text));
            Ok(())
        })?,
    )?;

    let tx = effects.clone();
    let submitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started = submitted.clone();
    ctx.set(
        "submit",
        lua.create_function(move |_, (text, opts): (String, Option<Table>)| {
            const FN: &str = "ctx.submit";
            if text.trim().is_empty() {
                return Err(fail(FN, "the text is empty"));
            }
            let mut mentions = Vec::new();
            if let Some(opts) = opts {
                for pair in opts.pairs::<String, Value>() {
                    let (key, value) = pair?;
                    if key != "mentions" {
                        return Err(fail(FN, format!("unknown option {key:?}")));
                    }
                    let Value::Table(list) = value else {
                        return Err(fail(FN, "`mentions` is a list of paths"));
                    };
                    for path in list.sequence_values::<String>() {
                        mentions.push(path.map_err(|_| fail(FN, "`mentions` is a list of paths"))?);
                    }
                }
            }
            if submitted.swap(true, Ordering::SeqCst) {
                return Err(fail(FN, "the command already submitted a turn"));
            }
            let _ = tx.send(Effect::Submit(Submission { text, mentions }));
            Ok(())
        })?,
    )?;

    let tx = effects.clone();
    ctx.set(
        "compact",
        lua.create_function(move |_, opts: Option<Table>| {
            const FN: &str = "ctx.compact";
            let mut words = Vec::new();
            if let Some(opts) = opts {
                let (mut focus, mut instructions) = (None, None);
                for pair in opts.pairs::<String, Value>() {
                    let (key, value) = pair?;
                    let text = match value {
                        Value::Nil => None,
                        Value::String(text) => Some(text.to_str()?.trim().to_string()),
                        _ => return Err(fail(FN, format!("`{key}` must be a string"))),
                    };
                    match key.as_str() {
                        "focus" => focus = text,
                        "instructions" => instructions = text,
                        _ => return Err(fail(FN, format!("unknown option {key:?}"))),
                    }
                }
                // What the user wants kept leads, as a hook's instructions
                // follow the user's words.
                words.extend(
                    focus
                        .into_iter()
                        .chain(instructions)
                        .filter(|t| !t.is_empty()),
                );
            }
            if started.swap(true, Ordering::SeqCst) {
                return Err(fail(FN, "the command already started a turn"));
            }
            let words = (!words.is_empty()).then(|| words.join("\n\n"));
            let _ = tx.send(Effect::Compact(words));
            Ok(())
        })?,
    )?;

    let tx = effects.clone();
    ctx.set(
        "inject",
        lua.create_function(move |_, note: Value| {
            let _ = tx.send(Effect::Inject(note_spec(&note)?));
            Ok(())
        })?,
    )?;

    let tx = effects;
    ctx.set(
        "set_title",
        lua.create_function(move |_, text: String| {
            if text.trim().is_empty() {
                return Err(fail("ctx.set_title", "the title is empty"));
            }
            let _ = tx.send(Effect::SetTitle(text));
            Ok(())
        })?,
    )?;

    ctx.set(
        "cancelled",
        lua.create_function(move |_, ()| Ok(cancel.is_cancelled()))?,
    )?;
    Ok(ctx)
}

fn fail(function: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{function}: {reason}"))
}

const NOTE_KEYS: &[&str] = &[
    "key",
    "text",
    "kind",
    "attach",
    "lifetime",
    "on_compact",
    "priority",
    "untrusted",
];

/// A `NoteSpec` from the table a script passed. An unknown key and a wrong
/// type are errors that name the field.
fn note_spec(value: &Value) -> mlua::Result<NoteSpec> {
    const FN: &str = "ctx.inject";
    let Value::Table(table) = value else {
        return Err(fail(FN, "expected a note table"));
    };
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        match &key {
            Value::String(name) if NOTE_KEYS.contains(&&*name.to_str()?) => {}
            Value::String(name) => {
                return Err(fail(
                    FN,
                    format!("unknown field {:?}", name.to_string_lossy()),
                ));
            }
            _ => return Err(fail(FN, "the note has a key that is not a name")),
        }
    }
    let data = json::from_lua(value)?;
    serde_json::from_value::<NoteSpec>(data).map_err(|e| fail(FN, e))
}

/// Read a `CommandSpec` and its `run` function from the table a script
/// registered. Strict: an unknown key and a wrong type are errors.
fn parse_spec(table: &Table) -> mlua::Result<(CommandSpec, Function)> {
    const FN: &str = "rb.commands.register";
    let mut spec = CommandSpec::default();
    let mut run = None;
    let mut described = false;
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(name) = &key else {
            return Err(fail(FN, "the spec has a key that is not a name"));
        };
        let name = name.to_str()?.to_string();
        let wrong = |expected: &str| fail(FN, format!("`{name}` must be {expected}"));
        match name.as_str() {
            "description" => match value {
                Value::String(text) => {
                    spec.description = text.to_str()?.to_string();
                    described = true;
                }
                _ => return Err(wrong("a string")),
            },
            "arg_hint" => match value {
                Value::String(text) => spec.arg_hint = Some(text.to_str()?.to_string()),
                _ => return Err(wrong("a string")),
            },
            "hidden" => match value {
                Value::Boolean(flag) => spec.hidden = flag,
                _ => return Err(wrong("a boolean")),
            },
            "aliases" => match value {
                Value::Table(list) => {
                    for alias in list.sequence_values::<String>() {
                        let alias = alias.map_err(|_| wrong("a list of strings"))?;
                        if !valid_name_part(&alias) {
                            return Err(fail(
                                FN,
                                format!("the alias {alias:?} is not [a-z0-9_.-]{{1,64}}"),
                            ));
                        }
                        spec.aliases.push(alias);
                    }
                }
                _ => return Err(wrong("a list of strings")),
            },
            "args" => match value {
                Value::Table(list) => {
                    for entry in list.sequence_values::<Value>() {
                        spec.args.push(parse_arg(&entry?)?);
                    }
                }
                _ => return Err(wrong("a list of tables")),
            },
            "run" => match value {
                Value::Function(function) => run = Some(function),
                _ => return Err(wrong("a function")),
            },
            other => return Err(fail(FN, format!("unknown field `{other}`"))),
        }
    }
    if !described {
        return Err(fail(FN, "`description` is required"));
    }
    let run = run.ok_or_else(|| fail(FN, "`run` is required"))?;
    Ok((spec, run))
}

fn parse_arg(value: &Value) -> mlua::Result<ArgSpec> {
    const FN: &str = "rb.commands.register";
    let Value::Table(table) = value else {
        return Err(fail(FN, "each entry of `args` is a table"));
    };
    let mut name = None;
    let mut arg = ArgSpec {
        name: String::new(),
        required: false,
        description: None,
        complete: None,
    };
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = &key else {
            return Err(fail(FN, "an argument has a key that is not a name"));
        };
        let key = key.to_str()?.to_string();
        let wrong = |expected: &str| fail(FN, format!("args[].{key} must be {expected}"));
        match (key.as_str(), value) {
            ("name", Value::String(text)) => name = Some(text.to_str()?.to_string()),
            ("name", _) => return Err(wrong("a string")),
            ("required", Value::Boolean(flag)) => arg.required = flag,
            ("required", _) => return Err(wrong("a boolean")),
            ("description", Value::String(text)) => {
                arg.description = Some(text.to_str()?.to_string());
            }
            ("description", _) => return Err(wrong("a string")),
            ("complete", Value::String(source)) => {
                let source = source.to_str()?.to_string();
                if !NAMED_SOURCES.contains(&source.as_str()) {
                    return Err(fail(
                        FN,
                        format!(
                            "args[].complete {source:?} is not a source. Use a list of values or one \
                             of {}",
                            NAMED_SOURCES.join(", ")
                        ),
                    ));
                }
                arg.complete = Some(CommandComplete::Source(source));
            }
            ("complete", Value::Table(list)) => {
                let values: Vec<String> = list
                    .sequence_values::<String>()
                    .collect::<Result<_, _>>()
                    .map_err(|_| wrong("a list of strings"))?;
                arg.complete = Some(CommandComplete::Values(values));
            }
            ("complete", Value::Function(_)) => {
                return Err(fail(
                    FN,
                    "args[].complete as a function is not supported: give a list of values or a \
                     source name",
                ));
            }
            ("complete", _) => return Err(wrong("a list of strings or a source name")),
            (other, _) => return Err(fail(FN, format!("unknown field args[].{other}"))),
        }
    }
    arg.name = name.ok_or_else(|| fail(FN, "each argument needs a `name`"))?;
    Ok(arg)
}

/// The name a caller means. A plugin means its own `<plugin>:<name>` first,
/// then the name as given. The user's and the project's files may also use a
/// short name, an alias or a full name for any command, as `RunCommand`
/// does: the word is looked up in what the session offers right now, and a
/// word two commands answer to is refused with the choices. `None` when
/// nothing answers to it.
fn meant_name(
    state: &CommandsApi,
    owner: &Owner,
    name: &str,
    function: &str,
) -> mlua::Result<Option<String>> {
    if let Owner::Plugin(plugin) = owner {
        let registry = state.registry.lock().unwrap_or_else(|e| e.into_inner());
        let own = full_name(Some(plugin), name);
        return Ok(Some(if registry.get(&own).is_some() {
            own
        } else {
            name.to_string()
        }));
    }
    let entries = state.visible();
    match catalog::resolve(&entries, name) {
        // An alias stays an alias: switching it off leaves the command.
        Ok(entry) if entry.info.aliases.iter().any(|alias| alias == name) => {
            Ok(Some(name.to_string()))
        }
        Ok(entry) => Ok(Some(entry.info.name.clone())),
        Err(ambiguous @ catalog::Unresolved::Ambiguous(_)) => {
            Err(fail(function, ambiguous.message(name)))
        }
        Err(catalog::Unresolved::Unknown) => Ok(None),
    }
}

pub fn install(lua: &Lua, api: &CommandsApi) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "commands")?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.commands.register",
            "fun(name: string, spec: { description: string, run: fun(ctx: table), args: table[]?, \
             arg_hint: string?, aliases: string[]?, hidden: boolean? })",
            "Register a command that runs in the daemon, so a headless client can run it too. A \
             plugin's command is named `<plugin>:<name>` and answers to the short `<name>` when \
             nothing else does. The user's and the project's commands have bare names, as do the \
             runtime's (`compact`), and the user's file registers first, so its command stands. `run(ctx)` runs as a callback and may wait. `ctx` has \
             `session_id`, `name`, `args` (split on whitespace, quotes honored), `raw`, `origin` \
             and the functions `reply(text)` (shown to the user, never to the model), \
             `submit(text, { mentions = paths })` (starts a user turn with the text once the \
             command returns), `compact({ focus, instructions })` (compacts the conversation \
             once the command returns, the words telling the summary what to keep), `inject(note)`, `set_title(text)` and `cancelled()`. An argument's \
             `complete` is a list of values or one of `files`, `agents`, `skills` and `models` (every registered provider's models, as `provider/model`): a \
             function is not supported, because a client completes without asking the daemon.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
        move |lua, (name, spec): (String, Table)| {
            const FN: &str = "rb.commands.register";
            let owner = registering_owner(lua, FN)?;
            if !valid_name_part(&name) {
                return Err(fail(
                    FN,
                    format!("the name {name:?} is not [a-z0-9_.-]{{1,64}}"),
                ));
            }
            let (spec, run) = parse_spec(&spec)?;
            // A runtime component's commands are the harness's own and keep
            // bare names, as the user's do. A plugin that only has a
            // component's name is a plugin.
            let plugin = owner
                .plugin()
                .filter(|plugin| !rb_lua::plugin_api::PluginApi::of(lua).is_runtime(plugin))
                .map(str::to_string);
            let full = full_name(plugin.as_deref(), &name);
            let entry = Registered {
                name: full.clone(),
                plugin,
                local: name,
                owner: owner.key(),
                spec,
                action: Action::Lua,
            };
            state
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .register(entry)
                .map_err(|e| fail(FN, e))?;
            state
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .register(lua, full, run)?;
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.commands.unregister",
            "fun(name: string)",
            "Remove a command the caller registered. The user's and the project's files may remove \
             any command that was registered, and name it by its full or short name.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
        move |lua, name: String| {
            const FN: &str = "rb.commands.unregister";
            let owner = registering_owner(lua, FN)?;
            // A name nothing answers to removes nothing, as before.
            let full = meant_name(&state, &owner, &name, FN)?.unwrap_or(name);
            let mut registry = state.registry.lock().unwrap_or_else(|e| e.into_inner());
            let removed = registry
                .unregister(&full, &owner.key())
                .map_err(|e| fail(FN, e))?;
            if removed {
                state
                    .callbacks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&full);
            }
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.commands.disable",
            "fun(name: string)",
            "Hide a command from every list and refuse to run it, whichever source it comes from. \
             A plugin may disable its own. The user's and the project's files may disable any, by \
             its full name, its short name or an alias. They run before the plugins, so a word \
             nothing answers to yet is resolved once the plugins loaded. A name that two commands \
             answer to is an error. One that none does once the load is done switches nothing \
             off and says so as an info diagnostic.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
        move |lua, name: String| {
            const FN: &str = "rb.commands.disable";
            let owner = registering_owner(lua, FN)?;
            let full = match meant_name(&state, &owner, &name, FN)? {
                Some(full) => full,
                // A disabled command is no longer offered, so a second call
                // finds nothing to resolve.
                None if state
                    .registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_disabled(&name) =>
                {
                    name
                }
                // An MCP prompt (`server:prompt`) is not offered until its
                // server connects, after the files that disable it have
                // run.
                None if name.contains(':') => name,
                // The user's and the project's files run before the
                // plugins: the word is resolved once they registered, and
                // one nothing answers to then is a typo.
                None if matches!(owner, Owner::User | Owner::Project) => {
                    state
                        .deferred
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name, owner));
                    return Ok(());
                }
                None => {
                    return Err(fail(
                        FN,
                        format!(
                            "no command answers to {name:?}. Use a full name, a short name that \
                             one plugin's command has, or an alias"
                        ),
                    ));
                }
            };
            state
                .registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .disable(&full, &owner.key())
                .map_err(|e| fail(FN, e))
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.commands.list",
            "fun(): { name: string, short: string?, description: string, owner: string, args: table[] }[]",
            "The commands the session offers that no server is behind: registered commands, \
             built-ins and skills. A client's `ListCommands` also lists the prompts of MCP servers.",
        )
        .vms(&[VmKind::Session]),
        move |lua, ()| {
            let rows = lua.create_table()?;
            for (index, entry) in state.visible().into_iter().enumerate() {
                let info = entry.info;
                let row = lua.create_table()?;
                row.set("name", info.name)?;
                row.set("short", info.short)?;
                row.set("description", info.description)?;
                row.set("owner", info.owner)?;
                let args = lua.create_table()?;
                for (at, arg) in info.args.into_iter().enumerate() {
                    let item = lua.create_table()?;
                    item.set("name", arg.name)?;
                    item.set("required", arg.required)?;
                    item.set("description", arg.description)?;
                    args.set(at + 1, item)?;
                }
                row.set("args", args)?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )
}
