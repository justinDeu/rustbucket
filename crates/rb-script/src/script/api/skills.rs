//! `rb.skills` (`lua-api.md` 13): where the session finds skills.
//!
//! `register_root` adds a directory of `<name>/SKILL.md` files to the
//! session's [`SkillRoots`]. The VM keeps the roots it was given and the ones
//! scripts add, and the session reads the result when its runtime is built.

use crate::plugins::valid_name_part;
use mlua::{Lua, Table, Value};
use rb_lua::attribution::{self, Owner};
use rb_lua::doc::{FnDoc, Phase, VmKind, bind};
use rb_tools::skills::{RegisteredRoot, SkillRoots, find_all};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The roots a session VM knows about, shared between its `rb.skills`
/// binding and the host.
#[derive(Clone, Default)]
pub struct SkillsApi {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    roots: SkillRoots,
    /// The session's working directory, which the project's skills are
    /// found from.
    cwd: Option<PathBuf>,
}

impl SkillsApi {
    /// Set what the session starts with: the user's and the project's
    /// directories and the plugins'. Registered roots stay.
    pub fn set_base(&self, base: SkillRoots, cwd: Option<PathBuf>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let registered = std::mem::take(&mut state.roots.registered);
        state.roots = SkillRoots { registered, ..base };
        state.cwd = cwd;
    }

    /// The roots scripts registered, in call order.
    pub fn registered(&self) -> Vec<RegisteredRoot> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .roots
            .registered
            .clone()
    }

    /// Every skill the VM's roots reach, for `rb.commands.list` and
    /// `rb.skills.list`.
    pub fn found(&self) -> Vec<rb_tools::skills::FoundSkill> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        find_all(&state.roots, state.cwd.as_deref())
    }
}

/// The owner a registration is made as, as a key. A registration by the
/// host's own Lua counts as the user's.
pub(super) fn registering_owner(lua: &Lua, function: &str) -> mlua::Result<Owner> {
    let attribution = attribution::check_registration(lua, function)?;
    Ok(match attribution.owner {
        Owner::Host => Owner::User,
        other => other,
    })
}

fn err(function: &str, reason: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(format!("{function}: {reason}"))
}

pub fn install(lua: &Lua, api: &SkillsApi) -> mlua::Result<()> {
    let namespace = super::super::namespace(lua, "skills")?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.skills.register_root",
            "fun(path: string, opts: { namespace: string? }?)",
            "Add a directory of `<name>/SKILL.md` files to the session's skills. A plugin's skills are \
             named `<plugin>:<name>`, and the user's and the project's keep bare names. `namespace` \
             names them another way: only the user's and the project's files may use one that is not \
             their own plugin's. The path is absolute or starts with `~`.",
        )
        .phase(Phase::Reg)
        .vms(&[VmKind::Session]),
        move |lua, (path, opts): (String, Option<Table>)| {
            const FN: &str = "rb.skills.register_root";
            let owner = registering_owner(lua, FN)?;
            let dir = rb_tools::scope::expand_home(&path);
            if !dir.is_absolute() {
                return Err(err(FN, format!("the path {path:?} is not absolute")));
            }
            let mut namespace = None;
            if let Some(opts) = opts {
                for pair in opts.pairs::<Value, Value>() {
                    let (key, _) = pair?;
                    match &key {
                        Value::String(key) if key.to_str()? == "namespace" => {}
                        other => {
                            return Err(err(FN, format!("unknown option {}", describe(other))));
                        }
                    }
                }
                namespace = opts.get::<Option<String>>("namespace")?;
            }
            match (&owner, namespace) {
                (_, Some(name)) if !valid_name_part(&name) => {
                    return Err(err(
                        FN,
                        format!("the namespace {name:?} is not [a-z0-9_.-]{{1,64}}"),
                    ));
                }
                (Owner::Plugin(own), Some(name)) if *own != name => {
                    return Err(err(
                        FN,
                        format!(
                            "plugin {own} cannot name skills {name}:*. Leave out `namespace` for \
                             {own}:*"
                        ),
                    ));
                }
                (Owner::Plugin(own), _) => namespace = Some(own.clone()),
                (_, name) => namespace = name,
            }
            let root = RegisteredRoot {
                dir,
                namespace,
                owner: owner.key(),
            };
            let mut state = state.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.roots.registered.contains(&root) {
                state.roots.registered.push(root);
            }
            Ok(())
        },
    )?;

    let state = api.clone();
    bind(
        lua,
        &namespace,
        FnDoc::sig(
            "rb.skills.list",
            "fun(): { name: string, description: string, root: string, owner: string }[]",
            "The skills the session can reach, with the directory each came from and who owns that \
             directory.",
        )
        .vms(&[VmKind::Session]),
        move |lua, ()| {
            let rows = lua.create_table()?;
            for (index, found) in state.found().into_iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", found.skill.name)?;
                row.set("description", found.skill.description)?;
                row.set("root", found.root.to_string_lossy().to_string())?;
                row.set("owner", found.owner)?;
                rows.set(index + 1, row)?;
            }
            Ok(rows)
        },
    )
}

fn describe(value: &Value) -> String {
    match value {
        Value::String(text) => format!("{:?}", text.to_string_lossy()),
        other => other.type_name().to_string(),
    }
}
