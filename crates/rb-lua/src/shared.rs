//! The state one VM keeps beside its Lua heap: the deadline, the roots the
//! host has started, the registration windows, the module roots, the
//! environments, the descriptors. It lives in the VM's app data. A bare
//! `Lua` that a test made gets it the first time a function of this crate
//! touches it.

use crate::attribution::{Owner, Root};
use crate::deadline::{self, DeadlineState};
use crate::doc::FnDoc;
use crate::runtime_path::ModuleRoot;
use mlua::{Lua, RegistryKey};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::ThreadId;

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What `require` in one environment needs to know about it.
pub(crate) struct EnvRecord {
    pub owner: Owner,
    /// The start of the chunk names of files that run in the environment.
    pub prefix: String,
    pub table: RegistryKey,
    /// Module files that ran in this environment, by module name.
    pub own: RegistryKey,
    /// What `require` handed to this environment, by module name.
    pub seen: RegistryKey,
    /// Where each module of `own` came from, as a message names it.
    pub files: Mutex<BTreeMap<String, String>>,
    /// Modules being loaded now, to refuse a loop.
    pub loading: Mutex<BTreeSet<String>>,
    /// The environment keeps the full standard library and may `require` the
    /// names the stock `require` knows.
    pub full: bool,
}

pub(crate) struct Shared {
    pub deadline: Arc<DeadlineState>,
    /// The roots the host has started and not finished, per OS thread. Only
    /// one thread runs Lua at a time, but a thread that waits for the VM may
    /// already have pushed its root, and the running one must not see it.
    pub roots: Mutex<HashMap<ThreadId, Vec<Root>>>,
    pub windows: Mutex<Vec<Owner>>,
    pub module_roots: Mutex<Vec<ModuleRoot>>,
    pub envs: Mutex<HashMap<Owner, Arc<EnvRecord>>>,
    pub docs: Mutex<BTreeMap<String, FnDoc>>,
    pub features: Mutex<BTreeSet<String>>,
    /// The table of `rb` bindings, in the registry.
    pub rb: Mutex<Option<RegistryKey>>,
    /// Whether the bindings table is also the global `rb`. Hosts whose
    /// scripts do not yet run in environments keep it on.
    pub global_rb: AtomicBool,
    /// A weak-keyed table from each thread plugin code created to the root it
    /// inherited, in the registry.
    pub thread_roots: Mutex<Option<RegistryKey>>,
    /// The runtime-path searcher is in `package.searchers`.
    pub searcher: AtomicBool,
    /// The environment bootstrap's table, in the registry.
    pub bootstrap: Mutex<Option<RegistryKey>>,
    /// The VM's actor, once it has one.
    pub actor: Mutex<Option<crate::actor::ActorLink>>,
    /// The host coroutine the actor runs now.
    pub current: Mutex<Option<crate::actor::Current>>,
    /// How many loads (files, modules) run now.
    pub loading: AtomicUsize,
    /// The wrapper that makes waiting functions, in the registry.
    pub wait_factory: Mutex<Option<RegistryKey>>,
    /// `rb.Cancelled`, in the registry.
    pub cancelled: Mutex<Option<RegistryKey>>,
}

/// Counts a load while it runs.
pub(crate) struct Loading(Arc<Shared>);

impl Drop for Loading {
    fn drop(&mut self) {
        self.0.loading.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Shared {
    /// The state of `lua`, made on first use.
    pub fn of(lua: &Lua) -> mlua::Result<Arc<Shared>> {
        if let Some(shared) = lua.app_data_ref::<Arc<Shared>>() {
            return Ok(shared.clone());
        }
        let shared = Arc::new(Shared {
            deadline: Arc::new(DeadlineState::default()),
            roots: Mutex::new(HashMap::new()),
            windows: Mutex::new(Vec::new()),
            module_roots: Mutex::new(Vec::new()),
            envs: Mutex::new(HashMap::new()),
            docs: Mutex::new(BTreeMap::new()),
            features: Mutex::new(BTreeSet::new()),
            rb: Mutex::new(None),
            global_rb: AtomicBool::new(true),
            thread_roots: Mutex::new(None),
            searcher: AtomicBool::new(false),
            bootstrap: Mutex::new(None),
            actor: Mutex::new(None),
            current: Mutex::new(None),
            loading: AtomicUsize::new(0),
            wait_factory: Mutex::new(None),
            cancelled: Mutex::new(None),
        });
        deadline::install(lua, &shared.deadline)?;
        lua.set_app_data(shared.clone());
        Ok(shared)
    }

    /// The root this OS thread started most recently and has not finished.
    pub fn current_root(&self) -> Option<Root> {
        lock(&self.roots)
            .get(&std::thread::current().id())
            .and_then(|roots| roots.last().cloned())
    }

    /// Push `root` on this OS thread's stack and return the depth it found.
    pub fn push_root(&self, root: Root) -> usize {
        let mut roots = lock(&self.roots);
        let stack = roots.entry(std::thread::current().id()).or_default();
        let depth = stack.len();
        stack.push(root);
        depth
    }

    /// Cut this OS thread's stack back to `depth`.
    pub fn truncate_roots(&self, depth: usize) {
        let mut roots = lock(&self.roots);
        let id = std::thread::current().id();
        if let Some(stack) = roots.get_mut(&id) {
            stack.truncate(depth);
            if stack.is_empty() {
                roots.remove(&id);
            }
        }
    }

    pub fn registration_open(&self, owner: &Owner) -> bool {
        lock(&self.windows).iter().any(|open| open == owner)
    }

    /// Mark a load as running until the guard drops: a waiting call says
    /// `runs in a callback, not while the files load` then.
    pub fn loading(self: &Arc<Self>) -> Loading {
        self.loading.fetch_add(1, Ordering::SeqCst);
        Loading(self.clone())
    }

    pub fn is_loading(&self) -> bool {
        self.loading.load(Ordering::SeqCst) > 0
    }

    pub fn global_rb(&self) -> bool {
        self.global_rb.load(Ordering::Relaxed)
    }
}
