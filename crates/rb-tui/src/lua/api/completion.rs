//! `rb.ui.completion.register`: argument completion by a function.
//!
//! A command names a source in `complete = "<source>"`. The popup asks the
//! source for candidates for what is typed so far.

use super::super::*;
use super::spec;
use super::statusline::ui_doc;
use rb_lua::doc::{Phase, bind};

/// The sources the UI answers itself.
pub const BUILT_IN_SOURCES: [&str; 5] = ["themes", "layouts", "modes", "providers", "highlights"];
/// The most candidates a source gives. The popup shows a handful.
const MAX_CANDIDATES: usize = 200;

struct Source {
    /// The id of its function.
    callback: String,
    /// Who registered it, as `Owner::key` says.
    owner: String,
}

/// Source name to its function and its owner.
#[derive(Default)]
pub struct CompletionSources {
    sources: BTreeMap<String, Source>,
}

impl CompletionSources {
    pub fn callback(&self, source: &str) -> Option<&str> {
        self.sources.get(source).map(|s| s.callback.as_str())
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-')
        })
}

pub(in crate::lua) fn register(
    lua: &Lua,
    ui: &Table,
    registries: &UiRegistries,
) -> mlua::Result<()> {
    let completion = lua.create_table()?;
    let (sources, callbacks) = (registries.completions.clone(), registries.callbacks.clone());
    let regs = registries.clone();
    bind(
        lua,
        &completion,
        ui_doc(
            "rb.ui.completion.register",
            "fun(source: string, fn: fun(prefix: string, ctx: table): string[])",
            "Add a source of argument candidates. A command uses it as `complete = \"<source>\"`. The function gets what is typed of the argument and `ctx` with the command, the argument's position and the words before it. It may not wait.",
        )
        .phase(Phase::Reg),
        move |lua, (source, func): (String, mlua::Function)| {
            let who = "rb.ui.completion.register";
            if !valid_name(&source) {
                return Err(spec::error(
                    who,
                    format!("source name {source:?} must match [a-z0-9_.-]{{1,64}}"),
                ));
            }
            if BUILT_IN_SOURCES.contains(&source.as_str()) {
                return Err(spec::error(
                    who,
                    format!("'{source}' is a built-in source"),
                ));
            }
            let owner = rb_lua::attribution::check_registration(lua, who)?
                .owner
                .key();
            if !regs.claim_slot(lua, "completion source", &source, "source", false)? {
                return Ok(());
            }
            let mut sources = sources.lock().map_err(lock_err)?;
            let id = format!("completion.{source}");
            callbacks
                .lock()
                .map_err(lock_err)?
                .register(lua, id.clone(), func)?;
            sources.sources.insert(
                source,
                Source {
                    callback: id,
                    owner,
                },
            );
            Ok(())
        },
    )?;
    ui.set("completion", completion)
}

impl UiLuaHost {
    /// Whether a source registered with `rb.ui.completion.register` has this
    /// name.
    pub fn has_completion_source(&self, source: &str) -> bool {
        self.registries
            .completions
            .lock()
            .map(|sources| sources.callback(source).is_some())
            .unwrap_or(false)
    }

    /// Who registered a source, as `Owner::key` says.
    pub fn completion_owner(&self, source: &str) -> Option<String> {
        self.registries
            .completions
            .lock()
            .ok()?
            .sources
            .get(source)
            .map(|s| s.owner.clone())
    }

    /// The candidates a source gives for `prefix`.
    pub fn call_completion(
        &self,
        source: &str,
        prefix: &str,
        ctx: serde_json::Value,
    ) -> Result<Vec<String>> {
        let callback = self
            .registries
            .completions
            .lock()
            .map_err(|e| anyhow!("completion sources poisoned: {e}"))?
            .callback(source)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("no completion source named '{source}'"))?;
        let func = self
            .registries
            .callbacks
            .lock()
            .map_err(|e| anyhow!("callback table poisoned: {e}"))?
            .function(&self.lua, &callback)
            .map_err(lua_err)?
            .ok_or_else(|| anyhow!("callback '{callback}' not found"))?;
        let ctx = json_to_lua_value(&self.lua, &ctx).map_err(lua_err)?;
        let deadline =
            Instant::now() + std::time::Duration::from_millis(self.budget.status_segment_ms);
        let raw: Value = with_deadline(&self.lua, deadline, || {
            func.call::<Value>((prefix.to_string(), ctx))
        })
        .map_err(|e| anyhow!("completion '{source}': {e}"))?;
        let Value::Table(list) = raw else {
            return match raw {
                Value::Nil => Ok(Vec::new()),
                other => Err(anyhow!(
                    "completion '{source}' must return a list of strings, got {}",
                    spec::describe(&other)
                )),
            };
        };
        let mut out = Vec::new();
        for entry in list.sequence_values::<Value>().take(MAX_CANDIDATES) {
            match entry.map_err(lua_err)? {
                Value::String(s) => out.push(s.to_str().map_err(lua_err)?.to_string()),
                other => {
                    return Err(anyhow!(
                        "completion '{source}' must return strings, got {}",
                        spec::describe(&other)
                    ));
                }
            }
        }
        Ok(out)
    }
}
