//! Errors of a config file that do not stop it (Neovim style): a call the
//! file may not make, or a rule with a field of the wrong type, is an error
//! of that file and line, and the rest of the file runs. The loader moves
//! them into the load's errors.

use mlua::Lua;
use std::sync::{Arc, Mutex};

/// `(file:line, message)`.
pub type Problem = (String, String);

#[derive(Clone, Default)]
pub struct ConfigProblems(Arc<Mutex<Vec<Problem>>>);

impl ConfigProblems {
    pub fn of(lua: &Lua) -> Self {
        if let Some(problems) = lua.app_data_ref::<ConfigProblems>() {
            return problems.clone();
        }
        let problems = ConfigProblems::default();
        lua.set_app_data(problems.clone());
        problems
    }

    /// Record `message` as an error of the line that is calling.
    pub fn here(lua: &Lua, message: impl Into<String>) {
        let source = rb_lua::attribution::caller_location(lua)
            .unwrap_or_else(|| rb_lua::attribution::current_root(lua).label);
        Self::of(lua)
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((source, message.into()));
    }

    /// The errors recorded since the last take.
    pub fn take(&self) -> Vec<Problem> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
