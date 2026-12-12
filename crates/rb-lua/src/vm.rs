//! The VM both script hosts build on.

use crate::attribution::{self, Owner, Root};
use crate::deadline;
use crate::env::{self, Env, EnvSpec};
use crate::runtime_path;
use crate::shared::{Shared, lock};
use mlua::{Lua, LuaOptions, StdLib, Table, Value};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Which standard libraries the VM opens. The default is every safe one
/// (everything but `debug`). A script environment is made from them, so a set
/// without `package`, `coroutine`, `string`, `table`, `math`, `utf8`, `os`
/// builds no environment.
#[derive(Clone, Copy, Debug)]
pub struct StdlibSet(pub StdLib);

impl Default for StdlibSet {
    fn default() -> Self {
        Self(StdLib::ALL_SAFE)
    }
}

/// How long a script may run, by kind of call (plugins 8.3).
#[derive(Clone, Copy, Debug)]
pub struct Budgets {
    /// A user file, entry script or setup function.
    pub load: Duration,
    /// A callback: a hook, a command, a tool run.
    pub callback: Duration,
}

impl Default for Budgets {
    fn default() -> Self {
        Self {
            load: Duration::from_secs(5),
            callback: Duration::from_secs(2),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VmOptions {
    pub stdlib: StdlibSet,
    pub budgets: Budgets,
    /// Whether the table of `rb` bindings is also the global `rb`. A host
    /// whose scripts do not yet all run in environments keeps it on. With it
    /// off there is no `rb` in the global table, and a script gets one only
    /// through the view of its environment.
    pub global_rb: bool,
}

impl Default for VmOptions {
    fn default() -> Self {
        Self {
            stdlib: StdlibSet::default(),
            budgets: Budgets::default(),
            global_rb: true,
        }
    }
}

/// A Lua VM with the deadline hook installed on every thread, the string
/// metatable locked, the runtime path in place of `package.path`, and the
/// machinery for environments and attribution.
pub struct Vm {
    lua: Lua,
    shared: Arc<Shared>,
    budgets: Budgets,
}

impl Deref for Vm {
    type Target = Lua;

    fn deref(&self) -> &Lua {
        &self.lua
    }
}

/// A built-in module that failed to load: the chunk that failed and why.
#[derive(Debug)]
pub struct LoadError {
    pub chunk: String,
    pub source: mlua::Error,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.chunk, self.source)
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Ends a registration window when it drops.
pub struct RegistrationWindow {
    shared: Arc<Shared>,
    owner: Owner,
}

impl Drop for RegistrationWindow {
    fn drop(&mut self) {
        let mut windows = lock(&self.shared.windows);
        if let Some(at) = windows.iter().rposition(|open| *open == self.owner) {
            windows.remove(at);
        }
    }
}

impl Vm {
    pub fn new(options: VmOptions) -> mlua::Result<Self> {
        let lua = Lua::new_with(options.stdlib.0, LuaOptions::default())?;
        let shared = Shared::of(&lua)?;
        shared.global_rb.store(options.global_rb, Ordering::Relaxed);
        runtime_path::init(&lua)?;
        env::bootstrap(&lua)?;
        // `rb.has("selfdev")` is true in every build since self-dev became
        // a property of a session. Configs that test for it keep working.
        lock(&shared.features).insert("selfdev".to_string());
        Ok(Self {
            lua,
            shared,
            budgets: options.budgets,
        })
    }

    pub fn lua(&self) -> &Lua {
        &self.lua
    }

    pub fn budgets(&self) -> Budgets {
        self.budgets
    }

    /// Change the budgets. A test that needs a short load deadline uses it.
    pub fn set_budgets(&mut self, budgets: Budgets) {
        self.budgets = budgets;
    }

    /// The table of `rb` bindings.
    pub fn rb(&self) -> mlua::Result<Table> {
        rb_table(&self.lua)
    }

    /// Make an environment for `spec`.
    pub fn new_env(&self, spec: EnvSpec) -> mlua::Result<Env> {
        env::new_env(&self.lua, spec)
    }

    /// Run a file under the deadline. The chunk is named by its path.
    pub fn run_file(&self, path: &Path, budget: Duration) -> mlua::Result<()> {
        let source = std::fs::read_to_string(path)
            .map_err(|e| mlua::Error::RuntimeError(format!("reading {}: {e}", path.display())))?;
        // Lua shortens a file name from the left, keeping the line and
        // basename visible. It truncates a source string from the right.
        self.run_chunk(&format!("@{}", path.display()), &source, budget)
    }

    /// Run a chunk under the deadline.
    pub fn run_chunk(&self, name: &str, source: &str, budget: Duration) -> mlua::Result<()> {
        let _loading = self.shared.loading();
        deadline::with_budget(&self.lua, budget, "script budget exceeded", || {
            self.lua.load(source).set_name(name).exec()
        })
    }

    /// Run a chunk in an environment. See [`env::run_chunk_in`].
    pub fn run_chunk_in(
        &self,
        env: &Env,
        rel: &str,
        source: &str,
        budget: Duration,
    ) -> mlua::Result<()> {
        let _loading = self.shared.loading();
        env::run_chunk_in(&self.lua, env, rel, source, budget)
    }

    /// Count a load until the guard drops. The loader holds one across a
    /// whole build, setup and `config` functions included, so an effect
    /// refuses there as it does at the top level of a file.
    pub fn hold_loading(&self) -> LoadGuard {
        LoadGuard(self.shared.loading())
    }

    /// Run `f` with `root` as the root of every call it makes.
    pub fn with_root<R>(&self, root: Root, f: impl FnOnce() -> R) -> R {
        attribution::with_root(&self.lua, root, f)
    }

    /// [`with_root`](Self::with_root) under a deadline: what the host does to
    /// start a callback.
    pub fn call_as<R>(
        &self,
        root: Root,
        budget: Duration,
        exceeded: &'static str,
        f: impl FnOnce() -> mlua::Result<R>,
    ) -> mlua::Result<R> {
        self.with_root(root, || {
            deadline::with_budget(&self.lua, budget, exceeded, f)
        })
    }

    /// Accept registrations by `owner` until the returned window drops. The
    /// loader opens one while it runs the user's files and another while it
    /// runs the project's (plugins 2.4).
    pub fn open_registration(&self, owner: Owner) -> RegistrationWindow {
        lock(&self.shared.windows).push(owner.clone());
        RegistrationWindow {
            shared: self.shared.clone(),
            owner,
        }
    }

    /// Add a name `rb.has` answers true for.
    pub fn add_feature(&self, name: &str) {
        lock(&self.shared.features).insert(name.to_string());
    }

    /// Register embedded modules in `package.preload`, so `require` finds them
    /// by name. Each entry is the module name, its source and the chunk name.
    pub fn preload(
        &self,
        modules: &[(&'static str, &'static str, &'static str)],
    ) -> mlua::Result<()> {
        let package: Table = self.lua.globals().get("package")?;
        let preload: Table = package.get("preload")?;
        for &(name, source, chunk) in modules {
            let loader = self.lua.create_function(move |lua, ()| {
                lua.load(source).set_name(chunk).exec()?;
                Ok(true)
            })?;
            preload.set(name, loader)?;
        }
        Ok(())
    }

    /// [`preload`](Self::preload) the modules and `require` each in order,
    /// under `budget`. Each entry is the module name, its source and
    /// the chunk name. Built-ins are normal Lua modules, so a user can
    /// `require` them.
    pub fn load_modules(
        &self,
        modules: &[(&'static str, &'static str, &'static str)],
        budget: Duration,
    ) -> Result<(), LoadError> {
        let setup = |chunk: &str| {
            let chunk = chunk.to_string();
            move |source| LoadError { chunk, source }
        };
        let package: Table = self
            .lua
            .globals()
            .get("package")
            .map_err(setup("package"))?;
        let preload: Table = package.get("preload").map_err(setup("package.preload"))?;
        for &(name, source, chunk) in modules {
            let loader = self
                .lua
                .create_function(move |lua, ()| {
                    lua.load(source).set_name(chunk).exec()?;
                    Ok(true)
                })
                .map_err(setup(chunk))?;
            preload.set(name, loader).map_err(setup(chunk))?;
        }
        let require: mlua::Function = self
            .lua
            .globals()
            .get("require")
            .map_err(setup("require"))?;
        let _loading = self.shared.loading();
        for &(name, _, chunk) in modules {
            deadline::with_budget(&self.lua, budget, "script budget exceeded", || {
                require.call::<()>(name)
            })
            .map_err(setup(chunk))?;
        }
        Ok(())
    }
}

/// A load in progress, while it lives ([`Vm::hold_loading`]).
pub struct LoadGuard(#[allow(dead_code)] crate::shared::Loading);

/// The table of `rb` bindings of `lua`: one copy of what four hosts each
/// wrote as `ensure_rb_table`. It is kept in the registry, so a script that
/// reassigns the global `rb` does not move the bindings. While the VM keeps
/// the global `rb` it is that table.
pub fn rb_table(lua: &Lua) -> mlua::Result<Table> {
    let shared = Shared::of(lua)?;
    if let Some(key) = lock(&shared.rb).as_ref() {
        return lua.registry_value(key);
    }
    let table = if shared.global_rb() {
        match lua.globals().get::<Value>("rb")? {
            Value::Table(table) => table,
            Value::Nil => lua.create_table()?,
            other => {
                return Err(mlua::Error::RuntimeError(format!(
                    "global `rb` exists but is not a table (got {:?})",
                    other.type_name()
                )));
            }
        }
    } else {
        lua.create_table()?
    };
    if shared.global_rb() {
        lua.globals().set("rb", table.clone())?;
    }
    *lock(&shared.rb) = Some(lua.create_registry_value(table.clone())?);
    Ok(table)
}
