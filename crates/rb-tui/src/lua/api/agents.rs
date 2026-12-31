//! What a UI script needs to work with child agents: `rb.ui.agent` (the
//! roster and steering), `rb.ui.mention` (entries of the `@` completion) and
//! `rb.ui.on_submit` (a look at a message before it is sent).
//!
//! The mechanism lives here and in the runtime. What a mention shows and where
//! a message goes is policy, written in Lua (`rb.ui.agent_mentions`).

use super::super::*;
use super::effects::UiEffect;
use super::events::HandlerError;
use super::spec;
use super::statusline::ui_doc;
use crate::mention::MentionEntry;
use mlua::{UserData, UserDataFields, UserDataMethods};
use rb_lua::doc::{Phase, bind};

/// The most entries one source gives to the completion.
const MAX_ENTRIES: usize = 200;
/// Longest label or insert text, in characters.
const MAX_ENTRY_CHARS: usize = 200;
const MAX_STEER_BYTES: usize = 64 * 1024;
const DEFAULT_PRIORITY: i64 = 50;

struct MentionSource {
    callback: String,
    owner: String,
}

/// Mention sources in registration order.
#[derive(Default)]
pub struct MentionSources {
    list: Vec<(String, MentionSource)>,
}

struct SubmitHook {
    id: u64,
    callback: String,
    priority: i64,
    owner: String,
}

/// The functions `rb.ui.on_submit` added.
#[derive(Default)]
pub struct SubmitHooks {
    list: Vec<SubmitHook>,
    next: u64,
}

impl SubmitHooks {
    /// Forget every hook. A test that tries one answer after another starts
    /// from none.
    #[cfg(test)]
    pub(crate) fn clear_for_test(&mut self) {
        self.list.clear();
    }
}

/// What the submit hooks decided for a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Send the message as typed.
    Pass,
    /// Send this text in its place.
    Rewrite(String),
    /// Send `message` to the running child `child_id` and nothing to the
    /// session.
    Steer { child_id: String, message: String },
}

struct SubmitHandle {
    id: u64,
    registries: UiRegistries,
}

impl UserData for SubmitHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, this| Ok(format!("ui-submit-{}", this.id)));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("remove", |_, this, ()| {
            let removed = {
                let mut hooks = this.registries.submit_hooks.lock().map_err(lock_err)?;
                hooks
                    .list
                    .iter()
                    .position(|hook| hook.id == this.id)
                    .map(|at| hooks.list.remove(at))
            };
            if let Some(hook) = removed {
                this.registries
                    .callbacks
                    .lock()
                    .map_err(lock_err)?
                    .remove(&hook.callback);
            }
            Ok(())
        });
    }
}

fn valid_source(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

/// `text` without control characters, one line, at most `MAX_ENTRY_CHARS`.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ENTRY_CHARS)
        .collect()
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let agent = lua.create_table()?;

    let roster = registries.agents.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.list",
            "fun(): table[]",
            "The child agent runs of the session, oldest first: `id` (the child's session id, what `steer` takes), `alias`, `agent_id`, `focus`, `status` (`running`, `succeeded`, `failed` or `cancelled`), `model`, `reasoning_effort`, `context_window`, `last_usage`, `session_cost`, `activity`, `last_action`, `background`, `started_at`, `elapsed_ms`, `last_context_tokens` and cumulative `usage`. The same rows as `state.runs.by_id`, as a list.",
        ),
        move |lua, ()| {
            let rows = roster.lock().map_err(lock_err)?.clone();
            let list = lua.create_table()?;
            for (i, row) in rows.iter().enumerate() {
                list.set(i + 1, json_to_lua_value(lua, row)?)?;
            }
            Ok(list)
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.steer",
            "fun(child_id: string, message: string)",
            "Send `message` to the running child `child_id` (an `id` of `rb.ui.agent.list`), as the input does in the child's view. The message joins the child's next request. It grants the child no authority and starts no turn. A receipt arrives as the `ChildSteerReceipt` server event.",
        ),
        move |_, (child_id, message): (String, String)| {
            let who = "rb.ui.agent.steer";
            if child_id.trim().is_empty() {
                return Err(spec::error(who, "child_id is empty"));
            }
            if message.trim().is_empty() {
                return Err(spec::error(who, "message is empty"));
            }
            if message.len() > MAX_STEER_BYTES {
                return Err(spec::error(
                    who,
                    format!("message is over {MAX_STEER_BYTES} bytes"),
                ));
            }
            effects.push(UiEffect::Steer { child_id, message });
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.resume",
            "fun(child_id: string, message: string)",
            "Resume the finished child `child_id` (an `id` of `rb.ui.agent.list`) in the background: it runs another turn in its own session, with its history, and the parent hears when it ends as it does for a background child. The same validations as `spawn` with `resume` apply; a refusal arrives as an error notice.",
        ),
        move |_, (child_id, message): (String, String)| {
            let who = "rb.ui.agent.resume";
            if child_id.trim().is_empty() {
                return Err(spec::error(who, "child_id is empty"));
            }
            if message.trim().is_empty() {
                return Err(spec::error(who, "message is empty"));
            }
            if message.len() > MAX_STEER_BYTES {
                return Err(spec::error(
                    who,
                    format!("message is over {MAX_STEER_BYTES} bytes"),
                ));
            }
            effects.push(UiEffect::Resume { child_id, message });
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.apply",
            "fun(child_id: string, opts: { paths: string[]?, discard: boolean? }?)",
            "Apply the isolated child `child_id`'s changes to the parent's workspace, or with `discard = true` remove the child's copy without applying. `paths` limits the apply to those changed paths; absent means every changed path. The answer arrives as the `ChildChangesApplied` server event, conflicts and refusals named; a refusal (the child's work still runs, or the child has no isolated workspace) arrives as an error notice.",
        ),
        move |_, (child_id, opts): (String, Option<mlua::Table>)| {
            let who = "rb.ui.agent.apply";
            if child_id.trim().is_empty() {
                return Err(spec::error(who, "child_id is empty"));
            }
            let mut paths = None;
            let mut discard = false;
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["paths", "discard"])?;
                discard = spec::boolean(opts, who, "discard")?.unwrap_or(false);
                if let Ok(list) = opts.get::<mlua::Value>("paths")
                    && !matches!(list, Value::Nil)
                {
                    let Value::Table(list) = list else {
                        return Err(spec::error(who, "field 'paths' must be a list of strings"));
                    };
                    let mut asked = Vec::new();
                    for path in list.sequence_values::<String>() {
                        let path = path.map_err(|_| {
                            spec::error(who, "field 'paths' must be a list of strings")
                        })?;
                        if !path.trim().is_empty() {
                            asked.push(path);
                        }
                    }
                    if asked.is_empty() {
                        return Err(spec::error(who, "field 'paths' has no non-empty path"));
                    }
                    paths = Some(asked);
                }
            }
            effects.push(UiEffect::ApplyChild {
                child_id,
                paths,
                discard,
            });
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.changes",
            "fun(child_id: string)",
            "Ask for the changed files of the isolated child `child_id` against the workspace it started from. The answer arrives as the `ChildChangesListed` server event (`files`, `skipped`, `truncated`, `applied`, `workspace`); a child with no isolated workspace answers with an error. Ask again after an apply or a discard: the roster row's `changes` moved.",
        ),
        move |_, child_id: String| {
            if child_id.trim().is_empty() {
                return Err(spec::error("rb.ui.agent.changes", "child_id is empty"));
            }
            effects.push(UiEffect::ListChildChanges { child_id });
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.open",
            "fun(child_id: string)",
            "Switch the view to the agent `child_id` (an `id` of `rb.ui.agent.list`, at any depth) as the `/agents` picker does: its transcript fills the view, live while it runs, and the input talks to it as to any session. A message steers or queues behind its running turn, and runs a finished one again. The attached session stays attached, and its draft waits for the way back.",
        ),
        move |_, child_id: String| {
            if child_id.trim().is_empty() {
                return Err(spec::error("rb.ui.agent.open", "child_id is empty"));
            }
            effects.push(UiEffect::AgentNav(format!("agent.open.{child_id}")));
            Ok(())
        },
    )?;

    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.back",
            "fun()",
            "Go up a level from a child's view: to the agent that started it, or to the main session. Nothing happens, besides a notice, when no child is open.",
        ),
        move |_, ()| {
            effects.push(UiEffect::AgentNav("agent.back".to_string()));
            Ok(())
        },
    )?;
    let effects = registries.effects.clone();
    bind(
        lua,
        &agent,
        ui_doc(
            "rb.ui.agent.main",
            "fun()",
            "Return directly to the main session and its draft from any depth.",
        ),
        move |_, ()| {
            effects.push(UiEffect::AgentNav("agent.main".to_string()));
            Ok(())
        },
    )?;
    ui.set("agent", agent)?;

    let mention = lua.create_table()?;
    let regs = registries.clone();
    bind(
        lua,
        &mention,
        ui_doc(
            "rb.ui.mention.register",
            "fun(source_id: string, fn: fun(query: string, ctx: table): { label: string, insert: string?, detail: string? }[]?)",
            "Add entries to the completion under the input that an `@` at the start of the input or after whitespace opens. The function runs as the query changes, with what is typed after the `@` and `ctx` (`session_id`, `input`, and `trigger`, the byte offset of the `@`). Each entry shows as `label` with the dimmed `detail`, and choosing it puts `@` and `insert` (default: `label`) in the input. The entries come before the files and MCP resources, and a name a file already has is the file's. The completion filters them by the query as well. A query that holds a `/` is a path, and no source is asked. It may not wait. At most 200 entries per source.",
        )
        .phase(Phase::Reg),
        move |lua, (source, func): (String, mlua::Function)| {
            let who = "rb.ui.mention.register";
            if !valid_source(&source) {
                return Err(spec::error(
                    who,
                    format!("source id {source:?} must match [a-z0-9_.-]{{1,64}}"),
                ));
            }
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            if !regs.claim_slot(lua, "mention source", &source, "source", false)? {
                return Ok(());
            }
            let callback = format!("mention.{source}");
            regs.callbacks
                .lock()
                .map_err(lock_err)?
                .register(lua, callback.clone(), func)?;
            let mut sources = regs.mentions.lock().map_err(lock_err)?;
            let entry = MentionSource { callback, owner };
            match sources.list.iter_mut().find(|(id, _)| *id == source) {
                Some(slot) => slot.1 = entry,
                None => sources.list.push((source, entry)),
            }
            Ok(())
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &mention,
        ui_doc(
            "rb.ui.mention.collect",
            "fun(query: string, ctx?: table): { label: string, insert: string, detail: string?, source: string }[]",
            "Run the registered sources for `query` and give their entries: what the `@` completion lists beside the files and MCP resources. `ctx` defaults to `{ session_id, input }` of the session on screen; a caller passes more (the completion adds `trigger`, the byte offset of the `@`). Each entry carries the `source` it came from. A source that fails gives no entries, and its failure shows as a notice. At most 200 entries per source.",
        )
        .phase(Phase::Run),
        move |lua, (query, ctx): (String, Option<mlua::Table>)| {
            let who = "rb.ui.mention.collect";
            let ctx = match ctx {
                Some(table) => crate::lua::lua_value_to_json_serde(Value::Table(table))
                    .map_err(|e| spec::error(who, e.to_string()))?,
                None => default_mention_ctx(&regs),
            };
            if !ctx.is_object() {
                return Err(spec::error(who, "ctx must be a table"));
            }
            let (entries, errors) = run_mention_sources(lua, &regs, &query, &ctx);
            if !errors.is_empty()
                && let Ok(mut failures) = regs.handler_failures.lock()
            {
                failures.extend(errors);
            }
            let out = lua.create_table()?;
            for (at, (source, entry)) in entries.into_iter().enumerate() {
                let table = lua.create_table()?;
                table.set("label", entry.label.as_str())?;
                table.set("insert", entry.insert.as_str())?;
                if let Some(detail) = &entry.detail {
                    table.set("detail", detail.as_str())?;
                }
                table.set("source", source.as_str())?;
                out.set(at + 1, table)?;
            }
            Ok(out)
        },
    )?;

    let regs = registries.clone();
    bind(
        lua,
        &mention,
        ui_doc(
            "rb.ui.mention.has_sources",
            "fun(): boolean",
            "Whether any source was registered with `rb.ui.mention.register`, so a caller can skip `collect` when there is nothing to ask.",
        )
        .phase(Phase::Run),
        move |_lua, ()| {
            Ok(regs
                .mentions
                .lock()
                .map(|sources| !sources.list.is_empty())
                .unwrap_or(false))
        },
    )?;
    ui.set("mention", mention)?;

    let files = lua.create_table()?;
    let regs = registries.clone();
    bind(
        lua,
        &files,
        ui_doc(
            "rb.ui.files.scan",
            "fun(opts?: { root?: string }): string[]",
            "The files of a directory, as the `@` completion walks them: relative paths, the same ignore rules (dot directories, `target`, `node_modules`, binaries and the rest of the walk in `rb_tui::mention::scan_files`), at most 200. `root` defaults to the working directory of the session on screen. The walk is native and bounded; call it once where a list opens, never per keystroke.",
        )
        .phase(Phase::Run),
        move |lua, opts: Option<mlua::Table>| {
            let who = "rb.ui.files.scan";
            let root = match opts {
                Some(table) => {
                    spec::only_keys(&table, who, &["root"])?;
                    spec::string(&table, who, "root")?
                }
                None => None,
            };
            let root = match root {
                Some(root) => root,
                None => regs
                    .picker_ctx
                    .lock()
                    .map_err(lock_err)?
                    .working_dir
                    .clone()
                    .unwrap_or_default(),
            };
            if root.is_empty() {
                return Err(spec::error(who, "no working directory to scan"));
            }
            let paths = crate::mention::scan_files(std::path::Path::new(&root));
            let out = lua.create_table()?;
            for (at, path) in paths.into_iter().enumerate() {
                out.set(at + 1, path)?;
            }
            Ok(out)
        },
    )?;
    ui.set("files", files)?;

    let regs = registries.clone();
    bind(
        lua,
        ui,
        ui_doc(
            "rb.ui.on_submit",
            "fun(fn: fun(text: string, ctx: table): table?, opts: { priority: integer? }?): table",
            "Look at a message before it is sent to the session. The function gets the text and `ctx` (`session_id`) and returns nil to leave it, `{ text = <rewritten> }` to send other text, or `{ steer = { child_id = <id>, message = <text> } }` to send `message` to that running child instead of the session. Slash commands do not pass through it. Lower priority runs first, default 50. A function that returns `steer` ends the chain, and a rewrite goes on to the next. A function that fails costs only itself. Returns a handle with `remove()`. It may not wait.",
        )
        .phase(Phase::Reg),
        move |lua, (func, opts): (mlua::Function, Option<Table>)| {
            let who = "rb.ui.on_submit";
            let mut priority = DEFAULT_PRIORITY;
            if let Some(opts) = &opts {
                spec::only_keys(opts, who, &["priority"])?;
                priority = spec::integer(opts, who, "priority")?.unwrap_or(DEFAULT_PRIORITY);
            }
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            let mut hooks = regs.submit_hooks.lock().map_err(lock_err)?;
            hooks.next += 1;
            let id = hooks.next;
            let callback = format!("submit.{id}");
            regs.callbacks
                .lock()
                .map_err(lock_err)?
                .register(lua, callback.clone(), func)?;
            hooks.list.push(SubmitHook {
                id,
                callback,
                priority,
                owner,
            });
            Ok(SubmitHandle {
                id,
                registries: regs.clone(),
            })
        },
    )
}

impl UiLuaHost {
    /// Whether any source was registered with `rb.ui.mention.register`.
    pub fn has_mention_sources(&self) -> bool {
        self.registries
            .mentions
            .lock()
            .map(|sources| !sources.list.is_empty())
            .unwrap_or(false)
    }

    /// Whether any function was added with `rb.ui.on_submit`.
    pub fn has_submit_hooks(&self) -> bool {
        self.registries
            .submit_hooks
            .lock()
            .map(|hooks| !hooks.list.is_empty())
            .unwrap_or(false)
    }

    /// The entries every source gives for `query`, in registration order,
    /// each tagged with the source it came from. A source that fails gives
    /// none, and its failure comes back with them.
    pub fn call_mention_sources(
        &self,
        query: &str,
        ctx: &serde_json::Value,
    ) -> (Vec<(String, MentionEntry)>, Vec<HandlerError>) {
        run_mention_sources(&self.lua, &self.registries, query, ctx)
    }
}

/// The ctx `rb.ui.mention.collect` builds when the caller passed none: the
/// session on screen and the input's text, as the `@` completion hands them
/// over with its own `trigger` added.
fn default_mention_ctx(registries: &UiRegistries) -> serde_json::Value {
    let session_id = registries
        .picker_ctx
        .lock()
        .ok()
        .and_then(|ctx| ctx.session_id.clone());
    let input = registries
        .input
        .lock()
        .ok()
        .map(|mirror| mirror.text.clone())
        .unwrap_or_default();
    serde_json::json!({ "session_id": session_id, "input": input })
}

/// Run every registered mention source for `query`, in registration order,
/// each entry tagged with the source it came from: what the host asks while
/// a mention is typed, and what the `rb.ui.mention.collect` binding answers.
fn run_mention_sources(
    lua: &Lua,
    registries: &UiRegistries,
    query: &str,
    ctx: &serde_json::Value,
) -> (Vec<(String, MentionEntry)>, Vec<HandlerError>) {
    let budget_ms = registries
        .budget
        .lock()
        .map(|budget| budget.status_segment_ms)
        .unwrap_or(250);
    let sources: Vec<(String, String, String)> = match registries.mentions.lock() {
        Ok(sources) => sources
            .list
            .iter()
            .map(|(id, s)| (id.clone(), s.callback.clone(), s.owner.clone()))
            .collect(),
        Err(_) => return (Vec::new(), Vec::new()),
    };
    let (mut entries, mut errors) = (Vec::new(), Vec::new());
    for (id, callback, owner) in sources {
        match run_mention_source(lua, registries, budget_ms, &id, &callback, query, ctx) {
            Ok(found) => entries.extend(found.into_iter().map(|entry| (id.clone(), entry))),
            Err(e) => errors.push(HandlerError {
                owner,
                event: format!("mention source {id}"),
                message: e.to_string(),
            }),
        }
    }
    (entries, errors)
}

/// Run one mention source. A source that answers nothing gives no entries;
/// anything else it hands back must be a list of `{ label, insert, detail }`
/// tables.
fn run_mention_source(
    lua: &Lua,
    registries: &UiRegistries,
    budget_ms: u64,
    id: &str,
    callback: &str,
    query: &str,
    ctx: &serde_json::Value,
) -> Result<Vec<MentionEntry>> {
    let func = registries
        .callbacks
        .lock()
        .map_err(|e| anyhow!("callback table poisoned: {e}"))?
        .function(lua, callback)
        .map_err(lua_err)?
        .ok_or_else(|| anyhow!("callback '{callback}' not found"))?;
    let ctx = json_to_lua_value(lua, ctx).map_err(lua_err)?;
    let deadline = Instant::now() + std::time::Duration::from_millis(budget_ms);
    let raw: Value = with_deadline(lua, deadline, || {
        func.call::<Value>((query.to_string(), ctx))
    })
    .map_err(|e| anyhow!("{e}"))?;
    let list = match raw {
        Value::Nil => return Ok(Vec::new()),
        Value::Table(list) => list,
        other => {
            return Err(anyhow!(
                "must return a list of entries, got {}",
                spec::describe(&other)
            ));
        }
    };
    let who = format!("mention source '{id}'");
    let mut out = Vec::new();
    for entry in list.sequence_values::<Value>().take(MAX_ENTRIES) {
        let Value::Table(entry) = entry.map_err(lua_err)? else {
            return Err(anyhow!("{who}: each entry must be a table"));
        };
        spec::only_keys(&entry, &who, &["label", "insert", "detail"]).map_err(lua_err)?;
        let label = spec::string(&entry, &who, "label")
            .map_err(lua_err)?
            .map(|label| one_line(&label))
            .filter(|label| !label.trim().is_empty())
            .ok_or_else(|| anyhow!("{who}: field 'label' is required"))?;
        let insert = spec::string(&entry, &who, "insert")
            .map_err(lua_err)?
            .map(|insert| {
                insert
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_ENTRY_CHARS)
                    .collect::<String>()
            })
            .unwrap_or_else(|| label.clone());
        if insert.trim().is_empty() {
            return Err(anyhow!("{who}: field 'insert' is empty"));
        }
        let detail = spec::string(&entry, &who, "detail")
            .map_err(lua_err)?
            .map(|detail| one_line(&detail))
            .filter(|detail| !detail.trim().is_empty());
        out.push(MentionEntry {
            label,
            insert,
            detail,
        });
    }
    Ok(out)
}

impl UiLuaHost {
    /// Run the `rb.ui.on_submit` functions over a message. The first that
    /// steers decides; rewrites feed the next function.
    pub fn run_submit_hooks(
        &self,
        text: &str,
        ctx: &serde_json::Value,
    ) -> (SubmitOutcome, Vec<HandlerError>) {
        let mut hooks: Vec<(i64, u64, String, String)> = match self.registries.submit_hooks.lock() {
            Ok(hooks) => hooks
                .list
                .iter()
                .map(|h| (h.priority, h.id, h.callback.clone(), h.owner.clone()))
                .collect(),
            Err(_) => return (SubmitOutcome::Pass, Vec::new()),
        };
        hooks.sort_by_key(|(priority, id, ..)| (*priority, *id));
        let mut current = text.to_string();
        let mut rewritten = false;
        let mut errors = Vec::new();
        for (_, _, callback, owner) in hooks {
            match self.call_submit_hook(&callback, &current, ctx) {
                Ok(SubmitOutcome::Pass) => {}
                Ok(SubmitOutcome::Rewrite(text)) => {
                    current = text;
                    rewritten = true;
                }
                Ok(steer @ SubmitOutcome::Steer { .. }) => return (steer, errors),
                Err(e) => errors.push(HandlerError {
                    owner,
                    event: "on_submit".to_string(),
                    message: e.to_string(),
                }),
            }
        }
        let outcome = if rewritten {
            SubmitOutcome::Rewrite(current)
        } else {
            SubmitOutcome::Pass
        };
        (outcome, errors)
    }

    fn call_submit_hook(
        &self,
        callback: &str,
        text: &str,
        ctx: &serde_json::Value,
    ) -> Result<SubmitOutcome> {
        let who = "rb.ui.on_submit";
        let func = self
            .registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, callback)
            .map_err(lua_err)?
            .ok_or_else(|| anyhow!("callback '{callback}' not found"))?;
        let ctx = json_to_lua_value(&self.lua, ctx).map_err(lua_err)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.command_callback_ms);
        let raw: Value = with_deadline(&self.lua, deadline, || {
            func.call::<Value>((text.to_string(), ctx))
        })
        .map_err(|e| anyhow!("{e}"))?;
        let result = match raw {
            Value::Nil => return Ok(SubmitOutcome::Pass),
            Value::Table(result) => result,
            other => {
                return Err(anyhow!(
                    "{who}: must return nil or a table, got {}",
                    spec::describe(&other)
                ));
            }
        };
        spec::only_keys(&result, who, &["text", "steer"]).map_err(lua_err)?;
        let rewrite = spec::string(&result, who, "text").map_err(lua_err)?;
        let steer = spec::table(&result, who, "steer").map_err(lua_err)?;
        match (rewrite, steer) {
            (None, None) => Ok(SubmitOutcome::Pass),
            (Some(_), Some(_)) => Err(anyhow!("{who}: return `text` or `steer`, not both")),
            (Some(text), None) => Ok(SubmitOutcome::Rewrite(text)),
            (None, Some(steer)) => {
                let who = "rb.ui.on_submit steer";
                spec::only_keys(&steer, who, &["child_id", "message"]).map_err(lua_err)?;
                let child_id = spec::string(&steer, who, "child_id")
                    .map_err(lua_err)?
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| anyhow!("{who}: field 'child_id' is required"))?;
                let message = spec::string(&steer, who, "message")
                    .map_err(lua_err)?
                    .filter(|message| !message.trim().is_empty())
                    .ok_or_else(|| anyhow!("{who}: field 'message' is required"))?;
                if message.len() > MAX_STEER_BYTES {
                    return Err(anyhow!("{who}: message is over {MAX_STEER_BYTES} bytes"));
                }
                Ok(SubmitOutcome::Steer { child_id, message })
            }
        }
    }
}
