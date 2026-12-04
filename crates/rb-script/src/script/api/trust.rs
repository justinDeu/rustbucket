//! `rb.trust(path)`: the user's `init.lua` trusts a project root, as a
//! standing decision written in config. It is kept apart from the trust
//! records `state.json` holds: removing the line removes the trust.
//!
//! The project's files are still hashed. A project trusted this way loads
//! whatever its files hold now, and the load says so when they changed
//! since the last session (`loader`). Only the user's files may call it: a
//! project that calls it gets an error in its file and the rest of the file
//! runs.

use mlua::Lua;
use rb_lua::Owner;
use rb_lua::doc::{FnDoc, Phase, bind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const WHAT: &str = "rb.trust";

/// One project root the user's config trusts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigTrust {
    /// The root, with `~` expanded and links resolved where it exists.
    pub root: PathBuf,
    /// `file:line` of the call.
    pub source: String,
}

#[derive(Default)]
struct State {
    trusts: Vec<ConfigTrust>,
}

/// What `rb.trust` recorded in one VM.
#[derive(Clone, Default)]
pub struct ConfigTrusts(Arc<Mutex<State>>);

impl ConfigTrusts {
    pub fn of(lua: &Lua) -> Self {
        if let Some(trusts) = lua.app_data_ref::<ConfigTrusts>() {
            return trusts.clone();
        }
        let trusts = ConfigTrusts::default();
        lua.set_app_data(trusts.clone());
        trusts
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every root trusted so far, in call order.
    pub fn list(&self) -> Vec<ConfigTrust> {
        self.state().trusts.clone()
    }

    /// The call that trusts `root`, when one does.
    pub fn find(&self, root: &std::path::Path) -> Option<ConfigTrust> {
        let root = canonical(root.to_path_buf());
        self.state()
            .trusts
            .iter()
            .find(|trust| trust.root == root)
            .cloned()
    }
}

fn canonical(path: PathBuf) -> PathBuf {
    rb_tools::scope::canonicalize_lenient(&path).unwrap_or(path)
}

/// The root `raw` names: absolute or under `~/`, with no glob.
fn root_of(raw: &str) -> Result<PathBuf, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("a project root is required".to_string());
    }
    if raw.contains(['*', '?', '[', '{']) {
        return Err(format!(
            "{raw:?} is a pattern; rb.trust takes one directory, so name each project"
        ));
    }
    let path = rb_tools::scope::expand_home(raw);
    if !path.is_absolute() {
        return Err(format!("{raw:?} must be absolute or start with ~/"));
    }
    Ok(canonical(path))
}

pub fn install(lua: &Lua) -> mlua::Result<()> {
    let rb = rb_lua::rb_table(lua)?;
    let doc = FnDoc::sig(
        WHAT,
        "fun(path: string)",
        "Trust the project whose root is `path` (absolute or `~/`, one directory, no globs): its \
         .rustbucket/ code loads without the trust card. The user's init.lua only; a project that calls \
         it gets an error and the rest of its file runs. The files are still hashed: they load as \
         they are, and the session says so when they changed since the last one. Kept apart from \
         the trust records in state.json, so removing the line removes the trust.",
    )
    .phase(Phase::Reg);
    bind(lua, &rb, doc, move |lua, path: String| {
        let attribution = rb_lua::attribution::check_registration(lua, WHAT)?;
        let source = rb_lua::attribution::caller_location(lua)
            .unwrap_or_else(|| rb_lua::attribution::current_root(lua).label);
        let trusts = ConfigTrusts::of(lua);
        match attribution.owner {
            Owner::User => {}
            Owner::Project => {
                super::problems::ConfigProblems::here(
                    lua,
                    format!(
                        "{WHAT}: trust is the user's to give. A project cannot trust itself or \
                         another; put rb.trust({path:?}) in the user's init.lua"
                    ),
                );
                return Ok(());
            }
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "{WHAT}: only the user's init.lua may trust a project, not {}",
                    other.key()
                )));
            }
        }
        let root = root_of(&path).map_err(|e| mlua::Error::RuntimeError(format!("{WHAT}: {e}")))?;
        let mut state = trusts.state();
        if !state.trusts.iter().any(|trust| trust.root == root) {
            state.trusts.push(ConfigTrust { root, source });
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_is_one_absolute_directory() {
        assert!(root_of("/w/app").unwrap().is_absolute());
        assert!(root_of("relative/dir").is_err());
        assert!(root_of("~/code/*").is_err());
        assert!(root_of("/w/{a,b}").is_err());
        assert!(root_of(" ").is_err());
        if let Some(home) = std::env::var_os("HOME") {
            let expanded = root_of("~/some-project").unwrap();
            assert!(expanded.starts_with(canonical(PathBuf::from(home))));
        }
    }
}
