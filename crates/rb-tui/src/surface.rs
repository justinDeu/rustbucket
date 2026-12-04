//! The surface registries: hooks, replacements and surface definitions.
//!
//! A surface is a named part of the UI (`tool`, `statusline`, `approval`,
//! ...) that offers hooks, options and a full replacement, so every part can
//! be restyled and redrawn from Lua under one contract
//! ([`runtime/doc/surfaces.md`](../../runtime/doc/surfaces.md)). This module
//! is the machinery; no shipped surface uses it yet.
//!
//! One wrapper, [`call_hook`], runs every hook call: it resolves the chain
//! for `(name, key)` — the user's hooks over the plugins' over the host's —
//! builds `ctx` with a `default` that runs the next hook down, times each
//! call against the soft budgets of `rb.opt.ui.hooks`, catches errors by
//! drawing the built-in, and caches the result under the key the contract
//! names. A hook that errors three times in a row is disabled for the rest
//! of the build, the [`crate::renderer::RendererFailureState`] rule.

use crate::claims::ClaimOwner;
use crate::lua::{CallbackTable, UiLuaBudget, UiRegistries};
use crate::renderer::RendererFailureState;
use mlua::{Function, Lua, RegistryKey, Table, Value};
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::hash::{DefaultHasher, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The surface ids of the shipped UI. Each is public API: group names,
/// option paths, hook names and vm fields of a surface keep working, and a
/// change is a version bump with a line in `runtime/doc/surfaces.md`.
/// A surface's options live in its own file under `runtime/ui/options/`
/// (a surface with no file has no options yet); the ids here are the
/// contract, not the files that exist today.
pub const SURFACE_IDS: &[&str] = &[
    "tool",
    "transcript",
    "statusline",
    "input",
    "approval",
    "question",
    "picker",
    "autocomplete",
    "agents",
    "spinner",
    "scrollbar",
];

/// The budget class of a hook, which picks its soft budget
/// (`rb.opt.ui.hooks.budget_row_ms` / `budget_card_ms`) and its wall-clock
/// ceiling (`UiLuaBudget::hook_row_ms` / `hook_card_ms`). A `row` draws one
/// line (a statusline segment, a spinner); a `card` draws a block (a tool
/// call, an approval).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookClass {
    Row,
    Card,
}

impl HookClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Row => "row",
            Self::Card => "card",
        }
    }

    pub fn parse(word: &str) -> Result<Self, String> {
        match word {
            "row" => Ok(Self::Row),
            "card" => Ok(Self::Card),
            other => Err(format!("hook class {other:?}, not one of row, card")),
        }
    }
}

/// One hook a surface offers, as its definition declared it.
#[derive(Clone, Debug, PartialEq)]
pub struct HookDecl {
    pub class: HookClass,
    /// The keys the hook narrows by when it declares them, or `None` when
    /// any key goes. `*` is always allowed and decorates every call.
    pub keys: Option<Vec<String>>,
    /// Whether an answer may be cached by the vm it was asked about. False
    /// for an action hook (`picker.<id>.open`): its call does something, so
    /// asking again must run it again.
    pub cache: bool,
}

/// A surface definition, `rb.ui.surface.define(id, spec)`.
#[derive(Clone, Debug)]
pub struct SurfaceSpec {
    pub id: String,
    /// The surface's vm version. A hook that declares an older one is a load
    /// error naming where the change is written down.
    pub version: u32,
    /// The highlight group parts the surface owns, each under `ui.<id>.`,
    /// for `/highlight` and a later `/inspect`.
    pub groups: Vec<String>,
    /// The `option` table of the definition, parked in the registry: the
    /// defaults under `rb.opt.ui.<id>`. May hold functions. Shared, because
    /// a `RegistryKey` cannot be cloned and the spec is.
    pub defaults: Arc<RegistryKey>,
    pub hooks: BTreeMap<String, HookDecl>,
    /// Whether `rb.ui.replace` may take the surface over.
    pub replace: bool,
    pub owner: ClaimOwner,
    /// The file that defined the surface, for diagnostics.
    pub source: String,
}

/// One registered hook: the `(name, key)` slot as one owner holds it. A
/// re-`set` by the same owner replaces the entry; owners stack by rank.
#[derive(Clone, Debug)]
pub struct HookEntry {
    pub name: String,
    pub key: String,
    pub owner: ClaimOwner,
    /// The id of the function in the callback table.
    pub callback: String,
    /// The surface version the hook declared when it was set.
    pub version: u32,
    pub class: HookClass,
    /// Load order among equals, from the registry's counter.
    pub seq: u64,
    pub stats: CallStats,
}

impl HookEntry {
    /// A hook as `rb.ui.hook.set` installs it, with its counters at zero.
    pub fn new(
        name: String,
        key: String,
        owner: ClaimOwner,
        callback: String,
        version: u32,
        class: HookClass,
        seq: u64,
    ) -> Self {
        Self {
            name,
            key,
            owner,
            callback,
            version,
            class,
            seq,
            stats: CallStats::default(),
        }
    }
}

/// The counters and failure state of one callable the wrapper runs, shared
/// by hooks and option functions: how often it ran, its slowest call, its
/// over-budget calls, and whether its failures disabled it.
#[derive(Clone, Debug, Default)]
pub struct CallStats {
    pub calls: u64,
    pub max_us: u64,
    pub over_budget: u64,
    /// The over-budget calls of the last 10 s.
    overs: VecDeque<Instant>,
    warned: bool,
    /// How many distinct errors were reported of this callable. Past the
    /// cap the rest stay quiet, so the reported set cannot grow without
    /// end.
    distinct: usize,
    pub failure: RendererFailureState,
}

/// How many distinct errors of one callable are reported. The rest draw the
/// fallback as quietly as the repeats do.
pub(crate) const DISTINCT_REPORTS: usize = 5;

/// One finished call of a hook or an option function, as the wrapper hands
/// it to the accounting.
pub struct FinishedCall<'a> {
    pub us: u64,
    pub budget_us: u64,
    pub error: Option<&'a str>,
}

/// How a callable the wrapper runs is named in what it is blamed for: the
/// wording of its reports, and whether its failures count toward the
/// three-in-a-row disable.
struct Blame {
    /// `hook tool.call[shell] (plugin foo)`, or `the built-in of demo.card`.
    who: String,
    /// What a failure drew instead: hooks draw the built-in, the built-in
    /// leaves nothing.
    instead: &'static str,
    /// The built-in never disables: without it the surface draws nothing at
    /// all, on every call, forever.
    disable: bool,
}

impl Blame {
    fn hook(identity: &str) -> Blame {
        Blame {
            who: format!("hook {identity}"),
            instead: "Built-in shown.",
            disable: true,
        }
    }

    fn builtin(name: &str) -> Blame {
        Blame {
            who: format!("the built-in of {name}"),
            instead: "Nothing drawn.",
            disable: false,
        }
    }
}

impl CallStats {
    /// Record one finished call and say what wants reporting: a call over
    /// its soft budget three times in 10 s warns once per session; each
    /// distinct error is reported once; three errors in a row disable the
    /// callable for the rest of the build. Slowness never disables anything.
    fn record(
        &mut self,
        call: FinishedCall,
        now: Instant,
        blame: &Blame,
        reported: &mut BTreeSet<String>,
        reported_key: &str,
    ) -> Vec<CallNotice> {
        let FinishedCall {
            us,
            budget_us,
            error,
        } = call;
        let mut out = Vec::new();
        if let Some(error) = error {
            // Past the cap nothing is reported of this callable again, so
            // the shape is not even kept: the reported set holds at most a
            // handful of shapes per callable, whatever the callable draws.
            let unseen =
                self.distinct <= DISTINCT_REPORTS && reported.insert(reported_key.to_string());
            self.calls += 1;
            if blame.disable {
                self.failure.record_failure(error.to_string());
            }
            if unseen {
                self.distinct += 1;
                if self.distinct <= DISTINCT_REPORTS {
                    out.push(CallNotice {
                        error: true,
                        message: format!("E: {}: {error}. {}", blame.who, blame.instead),
                    });
                } else if self.distinct == DISTINCT_REPORTS + 1 {
                    out.push(CallNotice {
                        error: true,
                        message: format!(
                            "E: {}: further distinct errors are not reported this session.",
                            blame.who
                        ),
                    });
                }
            }
            return out;
        }
        self.calls += 1;
        self.max_us = self.max_us.max(us);
        if blame.disable {
            self.failure.record_success();
        }
        if us > budget_us {
            self.over_budget += 1;
            self.overs.push_back(now);
            let window = now.checked_sub(OVER_WINDOW).unwrap_or(now);
            while self.overs.front().is_some_and(|at| *at < window) {
                self.overs.pop_front();
            }
            if self.overs.len() >= 3 && !self.warned {
                self.warned = true;
                out.push(CallNotice {
                    error: false,
                    message: format!(
                        "{} took {} ms, budget {} ms",
                        blame.who,
                        millis(us),
                        millis(budget_us)
                    ),
                });
            }
        }
        out
    }
}

/// A full replacement of a surface, `rb.ui.replace(id, spec)`: the spec as
/// the replacer wrote it, with its `show` also in the callback table.
#[derive(Clone, Debug)]
pub struct Replacement {
    pub owner: ClaimOwner,
    pub show: String,
    /// The whole spec table, parked in the registry.
    pub spec: Arc<RegistryKey>,
    /// The file `rb.ui.replace` was called from, as the loader labels the
    /// root that ran it, for the notice that names a replacement which
    /// answers nothing.
    pub source: String,
}

/// The cache key of one hook call, as the contract names it: the hook and
/// its key as interned ids, the vm's hash, the width, the highlight
/// generation, the option patch generation, the hook generation, and
/// whether the call bypasses the surface's replacement
/// ([`without_replacement`]): a bypassed draw and a plain one answer
/// differently, so each keeps its own cache entries.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HookCacheKey {
    pub name: u32,
    pub key: u32,
    pub vm: u64,
    pub width: u16,
    pub hl: u64,
    pub options: u64,
    pub hooks: u64,
    pub bypassed: bool,
}

/// How many results one hook name keeps. The bound is per name, so the churn
/// of one surface — a 600-row picker — never evicts another's, like the
/// statusline beside it.
const CACHE_PER_HOOK: usize = 1024;

/// The results of one hook name, least recently used out at the bound. A
/// read moves an entry, so a row scanned again keeps its place.
/// One slot of the cache's intrusive list: the entry it holds, threaded to
/// its neighbours by index.
struct CacheSlot {
    key: HookCacheKey,
    value: Option<Arc<RegistryKey>>,
    prev: Option<u32>,
    next: Option<u32>,
}

/// The cache of one hook name: a bounded map of drawn nodes, the
/// least-recently-used out. A doubly-linked list threaded through the
/// slots by index keeps both ends O(1) — the newest at the head, the
/// eviction at the tail, a read unlinking its entry to the head — where a
/// tick counter made every insert at capacity scan the whole bound.
#[derive(Default)]
struct HookCache {
    slots: Vec<CacheSlot>,
    /// Detached slots, ready to hold a fresh entry.
    free: Vec<u32>,
    /// The slot of each live entry, by its key.
    at: HashMap<HookCacheKey, u32>,
    head: Option<u32>,
    tail: Option<u32>,
}

impl HookCache {
    fn len(&self) -> usize {
        self.at.len()
    }

    /// The entry of `key`, and its move to the head: a read is a use.
    fn get(&mut self, key: &HookCacheKey) -> Option<Arc<RegistryKey>> {
        let slot = *self.at.get(key)?;
        self.unlink(slot);
        self.push_front(slot);
        self.slots[slot as usize].value.clone()
    }

    fn insert(&mut self, key: HookCacheKey, value: Arc<RegistryKey>) {
        if let Some(&slot) = self.at.get(&key) {
            self.unlink(slot);
            self.push_front(slot);
            self.slots[slot as usize].value = Some(value);
            return;
        }
        let slot = match self.free.pop() {
            Some(free) => free,
            None => {
                self.slots.push(CacheSlot {
                    key: key.clone(),
                    value: None,
                    prev: None,
                    next: None,
                });
                u32::try_from(self.slots.len() - 1).expect("a cache of 4 billion nodes")
            }
        };
        self.slots[slot as usize].key = key.clone();
        self.slots[slot as usize].value = Some(value);
        self.at.insert(key, slot);
        self.push_front(slot);
        if self.at.len() > CACHE_PER_HOOK {
            let tail = self.tail.expect("over the bound means a live tail");
            self.unlink(tail);
            let (key, value, ..) = {
                let slot = &mut self.slots[tail as usize];
                (slot.key.clone(), slot.value.take(), slot.prev, slot.next)
            };
            debug_assert!(value.is_some(), "the tail is live");
            self.at.remove(&key);
            self.free.push(tail);
        }
    }

    fn unlink(&mut self, at: u32) {
        let (prev, next) = {
            let slot = &self.slots[at as usize];
            (slot.prev, slot.next)
        };
        match prev {
            Some(prev) => self.slots[prev as usize].next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.slots[next as usize].prev = prev,
            None => self.tail = prev,
        }
        let slot = &mut self.slots[at as usize];
        slot.prev = None;
        slot.next = None;
    }

    fn push_front(&mut self, at: u32) {
        let head = self.head;
        {
            let slot = &mut self.slots[at as usize];
            slot.prev = None;
            slot.next = head;
        }
        match head {
            Some(head) => self.slots[head as usize].prev = Some(at),
            None => self.tail = Some(at),
        }
        self.head = Some(at);
    }
}

/// The window the three over-budget calls of a warning sit in.
const OVER_WINDOW: Duration = Duration::from_secs(10);

/// The hook registries. One per UI host, so the parked Lua values (cache
/// entries, option defaults, replacement specs) belong to its VM.
#[derive(Default)]
pub struct SurfaceRegistry {
    surfaces: BTreeMap<String, SurfaceSpec>,
    /// Hook name to key to the hooks that hold it, highest rank first. The
    /// nesting lets the wrapper ask "is anything hooked here?" with two
    /// `&str` lookups and no allocation — the fast path asks on every call.
    hooks: BTreeMap<String, BTreeMap<String, Vec<HookEntry>>>,
    /// The replacements, by surface id: a stack, the active one (the
    /// highest rank, the latest among equals) first. The shipped built-in
    /// sits at the bottom at the host rank, so a plugin's or the user's
    /// replacement beats it and their `rb.ui.restore` reveals it again.
    replacements: BTreeMap<String, Vec<Replacement>>,
    generation: u64,
    next_seq: u64,
    next_callback: u64,
    /// Hook names and keys interned to ids, so a cache key carries numbers
    /// and no call allocates the strings it is made of.
    interned: Vec<String>,
    intern_ids: HashMap<String, u32>,
    /// The drawn results, one bounded cache per hook name.
    cache: HashMap<u32, HookCache>,
    /// Errors already reported, once each: `name\0owner\0message`.
    reported: BTreeSet<String>,
    /// The accounting of the callables that run through the wrapper without
    /// being registered hooks — surface option functions and replacements —
    /// by `stats_key(name, owner)`.
    unregistered: BTreeMap<String, CallStats>,
    /// The parked `ctx.opts` base of each surface, rebuilt when the option
    /// patches or the hook generation move: `(patch generation, hook
    /// generation, the parked table)`. Every hook call hands its ctx a
    /// fresh copy, nested tables included, so a hook writing to `ctx.opts`
    /// — or through it — changes no other call.
    opts: BTreeMap<String, (u64, u64, Arc<RegistryKey>)>,
    /// How many opts bases were built: what the tests pin the wrapper's
    /// caching on.
    opts_built: u64,
    /// Per-call opts copies handed out: zero on the fast path.
    opts_copied: u64,
    /// vm hashes the wrapper walked: zero on the fast path.
    hashed: u64,
    /// The soft budgets of `ui.hooks` as of a patch generation, so the
    /// config table is not read on every call.
    soft: Option<(u64, u64, u64)>,
}

/// One hook of the chain a call runs, with its function resolved.
#[derive(Clone)]
struct ChainStep {
    name: String,
    key: String,
    owner: ClaimOwner,
    class: HookClass,
    /// Whether the hook was set on `*` rather than this call's key. A
    /// specific hook of one rank runs before that rank's wildcard.
    wildcard: bool,
    seq: u64,
    /// The accounting key when the step is not a registered hook — a
    /// surface option function or a replacement — or `None` when it is.
    stats_key: Option<String>,
    function: Function,
}

/// The accounting key of a callable that is not a registered hook: a
/// surface option function or a replacement.
fn stats_key(name: &str, owner: &ClaimOwner) -> String {
    format!("{name}\u{0}{}", owner.key())
}

/// The accounting key of a surface's replacement.
fn replacement_stats_key(surface: &str, owner: &ClaimOwner) -> String {
    stats_key(surface, owner)
}

impl ChainStep {
    fn budget_us(&self, row: u64, card: u64) -> u64 {
        match self.class {
            HookClass::Row => row,
            HookClass::Card => card,
        }
    }
}

/// What [`SurfaceRegistry::record_call`] wants said out loud: whether it is
/// an error and the ready message.
pub struct CallNotice {
    pub error: bool,
    pub message: String,
}

/// A `rb.ui.hook.set` that passed validation: what the caller needs to
/// install the hook.
pub struct ValidatedHook {
    pub surface: String,
    pub class: HookClass,
    pub version: u32,
}

/// One row of `rb.ui.hook.list()`.
#[derive(Clone, Debug)]
pub struct HookRow {
    pub name: String,
    pub key: String,
    pub owner: String,
    pub version: u32,
    pub calls: u64,
    pub max_us: u64,
    pub over_budget: u64,
    pub disabled: bool,
    pub last_error: String,
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> mlua::Error {
    mlua::Error::RuntimeError("a registry lock is poisoned".into())
}

/// `tool.call[shell] (plugin foo)`: the hook, its key (a `*` hook has no
/// brackets) and the owner, with the host left out.
pub fn hook_identity(name: &str, key: &str, owner: &ClaimOwner) -> String {
    let keyed = if key == "*" {
        name.to_string()
    } else {
        format!("{name}[{key}]")
    };
    match owner {
        ClaimOwner::Host => keyed,
        other => format!("{keyed} ({})", other.key()),
    }
}

impl SurfaceRegistry {
    // -- surfaces ---------------------------------------------------------

    /// Install a definition, returning the one this replaced so the caller
    /// can drop its parked option table. The caller has settled the claim on
    /// the id.
    pub fn define(&mut self, spec: SurfaceSpec) -> Option<SurfaceSpec> {
        let previous = self.surfaces.insert(spec.id.clone(), spec);
        self.generation = self.generation.wrapping_add(1);
        previous
    }

    pub fn surface(&self, id: &str) -> Option<&SurfaceSpec> {
        self.surfaces.get(id)
    }

    pub fn surface_ids(&self) -> Vec<String> {
        self.surfaces.keys().cloned().collect()
    }

    /// The declaration of hook `name`, with the surface that offers it. The
    /// name splits on its **last** dot, so a surface id may itself hold dots
    /// (`picker.model`) while a hook name stays `<surface>.<hook>`.
    pub fn hook_decl(&self, name: &str) -> Option<(&SurfaceSpec, &HookDecl)> {
        let (surface, hook) = name.rsplit_once('.')?;
        let spec = self.surfaces.get(surface)?;
        let decl = spec.hooks.get(hook)?;
        Some((spec, decl))
    }

    /// Every hook name a surface defines, sorted, for suggestions.
    pub fn known_hook_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (id, spec) in &self.surfaces {
            for hook in spec.hooks.keys() {
                out.push(format!("{id}.{hook}"));
            }
        }
        out.sort();
        out
    }

    /// Check a `rb.ui.hook.set` against the definitions. Every refusal is a
    /// load error at the call site, so one plugin's mistake never touches
    /// another's.
    pub fn validate_hook(
        &self,
        name: &str,
        key: Option<&str>,
        version: Option<u32>,
    ) -> Result<ValidatedHook, String> {
        let key = key.unwrap_or("*");
        let Some((spec, decl)) = self.hook_decl(name) else {
            return Err(unknown_hook_message(name, &self.known_hook_names()));
        };
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(format!(
                "bad key {key:?} for hook {name:?}: a key is one word, or nothing for every call"
            ));
        }
        if let Some(keys) = &decl.keys
            && key != "*"
            && !keys.iter().any(|known| known == key)
        {
            return Err(format!(
                "bad key {key:?} for hook {name:?}: the surface {:?} declared the keys {} (or nothing, for every call)",
                spec.id,
                keys.join(", ")
            ));
        }
        if let Some(declared) = version
            && declared != spec.version
        {
            return Err(format!(
                "hook {name:?} declares version {declared}, the surface {:?} is at version {}: \
                 read its change in runtime/doc/surfaces.md and set the hook again",
                spec.id, spec.version
            ));
        }
        Ok(ValidatedHook {
            surface: spec.id.clone(),
            class: decl.class,
            version: version.unwrap_or(spec.version),
        })
    }

    // -- hooks ------------------------------------------------------------

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// A fresh sequence number, for load order among hooks of one rank.
    pub fn next_seq(&mut self) -> u64 {
        self.next_seq += 1;
        self.next_seq
    }

    /// The id a hook function is parked under in the callback table.
    pub fn next_callback_id(&mut self) -> String {
        self.next_callback += 1;
        format!("surface.hook.{}", self.next_callback)
    }

    /// Install a hook. A hook of the same owner on the same `(name, key)`
    /// is replaced; other owners stack. The slot keeps its reporting memory
    /// — a hook that already warned about its budget, or filled its distinct
    /// error reports, does not get a fresh report budget with every re-set —
    /// while the new function starts with a clean failure count.
    pub fn set_hook(&mut self, mut entry: HookEntry) {
        let bucket = self
            .hooks
            .entry(entry.name.clone())
            .or_default()
            .entry(entry.key.clone())
            .or_default();
        if let Some(at) = bucket.iter().position(|held| held.owner == entry.owner) {
            let held = bucket.remove(at);
            entry.stats.warned = held.stats.warned;
            entry.stats.overs = held.stats.overs;
            entry.stats.distinct = held.stats.distinct;
        }
        bucket.push(entry);
        bucket.sort_by(|a, b| {
            b.owner
                .rank()
                .cmp(&a.owner.rank())
                .then_with(|| a.seq.cmp(&b.seq))
        });
        self.generation = self.generation.wrapping_add(1);
    }

    /// Take the hooks `owner` set on `name` — on one key, or on every key it
    /// holds — and return their callback ids so the caller can drop the
    /// functions.
    pub fn del_hooks(&mut self, owner: &ClaimOwner, name: &str, key: Option<&str>) -> Vec<String> {
        let mut removed = Vec::new();
        if let Some(keys) = self.hooks.get_mut(name) {
            for (held_key, bucket) in keys.iter_mut() {
                if let Some(want) = key
                    && held_key.as_str() != want
                {
                    continue;
                }
                bucket.retain(|held| {
                    if &held.owner == owner {
                        removed.push(held.callback.clone());
                        false
                    } else {
                        true
                    }
                });
            }
            keys.retain(|_, bucket| !bucket.is_empty());
        }
        if self.hooks.get(name).is_some_and(|keys| keys.is_empty()) {
            self.hooks.remove(name);
        }
        if !removed.is_empty() {
            self.generation = self.generation.wrapping_add(1);
        }
        removed
    }

    /// Whether any hook of `name` is registered, on any key. The probe a
    /// caller that has no built-in of its own asks before it pays for a call:
    /// `false` means no call can reach Lua.
    pub fn any_hooked(&self, name: &str) -> bool {
        self.hooks.contains_key(name)
    }

    /// Whether a call of `name` on `key` has no hook to run: nothing on the
    /// key and nothing on `*`. Two `&str` lookups, no allocation — the fast
    /// path's first question, asked on every call of every surface. A hook
    /// left out of the chain (disabled, its callback gone) still counts as
    /// present: the slow path builds the real chain and decides again.
    fn chain_empty(&self, name: &str, key: &str) -> bool {
        match self.hooks.get(name) {
            None => true,
            Some(keys) => keys.get(key).is_none() && (key == "*" || keys.get("*").is_none()),
        }
    }

    /// The chain a call of `name` on `key` runs: the hooks of that key and
    /// the `*` hooks, the highest rank first, a specific key before the
    /// wildcard of the same rank, load order among equals. Hooks disabled by
    /// their failures, and ones whose function is gone from the callback
    /// table (a reload rebuilt it), are left out.
    fn chain(&self, name: &str, key: &str, lua: &Lua, callbacks: &CallbackTable) -> Vec<ChainStep> {
        let mut out = Vec::new();
        let Some(keys) = self.hooks.get(name) else {
            return out;
        };
        for (bucket_key, wildcard) in [(key, false), ("*", true)] {
            if wildcard && key == "*" {
                continue;
            }
            let Some(bucket) = keys.get(bucket_key) else {
                continue;
            };
            for entry in bucket {
                if entry.stats.failure.disabled_for_this_build {
                    continue;
                }
                let Some(function) = callbacks.function(lua, &entry.callback).ok().flatten() else {
                    continue;
                };
                out.push(ChainStep {
                    name: entry.name.clone(),
                    key: entry.key.clone(),
                    owner: entry.owner.clone(),
                    class: entry.class,
                    wildcard,
                    seq: entry.seq,
                    stats_key: None,
                    function,
                });
            }
        }
        out.sort_by(|a, b| {
            b.owner
                .rank()
                .cmp(&a.owner.rank())
                .then_with(|| a.wildcard.cmp(&b.wildcard))
                .then_with(|| a.seq.cmp(&b.seq))
        });
        out
    }

    /// Every hook, for `rb.ui.hook.list()`: by name and key, the owners of
    /// one slot in rank order.
    pub fn hook_rows(&self) -> Vec<HookRow> {
        let mut rows: Vec<HookRow> = self
            .hooks
            .values()
            .flat_map(|keys| keys.values())
            .flat_map(|bucket| bucket.iter())
            .map(|entry| HookRow {
                name: entry.name.clone(),
                key: entry.key.clone(),
                owner: entry.owner.key(),
                version: entry.version,
                calls: entry.stats.calls,
                max_us: entry.stats.max_us,
                over_budget: entry.stats.over_budget,
                disabled: entry.stats.failure.disabled_for_this_build,
                last_error: entry.stats.failure.last_error.clone(),
            })
            .collect();
        rows.sort_by(|a, b| (&a.name, &a.key).cmp(&(&b.name, &b.key)));
        rows
    }

    /// Record one finished call of a hook and say what wants reporting: the
    /// counters of its entry, and whether its failures just disabled it (a
    /// disable moves the generation, so the cached results of the chains
    /// that still named it go).
    pub fn record_call(
        &mut self,
        name: &str,
        key: &str,
        owner: &ClaimOwner,
        call: FinishedCall,
        now: Instant,
    ) -> Vec<CallNotice> {
        let identity = hook_identity(name, key, owner);
        let blame = Blame::hook(&identity);
        let distinct = match call.error {
            Some(error) => format!("{name}\u{0}{}\u{0}{}", owner.key(), error_shape(error)),
            None => String::new(),
        };
        // Inlined `entry_of`: its `&mut self` would hold the whole registry
        // across the `reported` take, which the split fields do not.
        let Some(entry) = self
            .hooks
            .get_mut(name)
            .and_then(|keys| keys.get_mut(key))
            .and_then(|bucket| bucket.iter_mut().find(|held| &held.owner == owner))
        else {
            return Vec::new();
        };
        let was_disabled = entry.stats.failure.disabled_for_this_build;
        // The reported set is taken out for the call: the entry holds a
        // mutable borrow of the registry that a second field cannot share.
        let mut reported = std::mem::take(&mut self.reported);
        let out = entry
            .stats
            .record(call, now, &blame, &mut reported, &distinct);
        self.reported = reported;
        if !was_disabled && entry.stats.failure.disabled_for_this_build {
            self.generation = self.generation.wrapping_add(1);
        }
        out
    }

    /// The same accounting for a callable that runs through the wrapper
    /// without being a registered hook — a surface option function or a
    /// replacement — keyed by `stats_key(name, owner)`, reporting under
    /// `identity`.
    pub fn record_unregistered(
        &mut self,
        key: &str,
        identity: &str,
        call: FinishedCall,
        now: Instant,
    ) -> Vec<CallNotice> {
        let blame = Blame::hook(identity);
        let distinct = match call.error {
            Some(error) => format!("{key}\u{0}{}", error_shape(error)),
            None => String::new(),
        };
        let stats = self.unregistered.entry(key.to_string()).or_default();
        let was_disabled = stats.failure.disabled_for_this_build;
        let mut reported = std::mem::take(&mut self.reported);
        let out = stats.record(call, now, &blame, &mut reported, &distinct);
        self.reported = reported;
        if !was_disabled && stats.failure.disabled_for_this_build {
            // Nothing is cached while the callable errors, so a disable
            // needs no generation of its own; it moves anyway for one
            // uniform rule.
            self.generation = self.generation.wrapping_add(1);
        }
        out
    }

    /// The built-in at the bottom of `name`'s chain failed: reported under
    /// the surface's own name, once per distinct error, and never disabled —
    /// without the built-in nothing of the surface draws at all.
    pub fn record_builtin(
        &mut self,
        name: &str,
        call: FinishedCall,
        now: Instant,
    ) -> Vec<CallNotice> {
        let key = format!("{name}\u{0}builtin");
        let blame = Blame::builtin(name);
        let distinct = match call.error {
            Some(error) => format!("{key}\u{0}{}", error_shape(error)),
            None => String::new(),
        };
        let stats = self.unregistered.entry(key).or_default();
        let mut reported = std::mem::take(&mut self.reported);
        let out = stats.record(call, now, &blame, &mut reported, &distinct);
        self.reported = reported;
        out
    }

    /// Whether an unregistered callable is disabled for the rest of the
    /// build.
    pub fn unregistered_disabled(&self, key: &str) -> bool {
        self.unregistered
            .get(key)
            .is_some_and(|stats| stats.failure.disabled_for_this_build)
    }

    // -- replacements -----------------------------------------------------

    /// Install a replacement, returning the one of the same owner it
    /// displaced so the caller can drop its callbacks and parked spec. The
    /// stack keeps the active replacement first: the highest rank, the
    /// latest among equals. The shipped built-ins sit at the bottom at the
    /// host rank, so a plugin's or the user's replacement beats one and its
    /// `rb.ui.restore` reveals the built-in again.
    pub fn replace(&mut self, id: &str, replacement: Replacement) -> Option<Replacement> {
        let stack = self.replacements.entry(id.to_string()).or_default();
        let at = stack
            .iter()
            .position(|held| held.owner == replacement.owner);
        let displaced = at.map(|at| stack.remove(at));
        let mut place = stack.len();
        for (at, held) in stack.iter().enumerate() {
            if held.owner.rank() < replacement.owner.rank() {
                place = at;
                break;
            }
        }
        stack.insert(place, replacement);
        self.generation = self.generation.wrapping_add(1);
        displaced
    }

    /// Take the topmost replacement of `id` down that `may_remove` accepts,
    /// for the caller to drop its callbacks and claim. A stack that empties
    /// goes, and the one below becomes the active replacement.
    pub fn restore(
        &mut self,
        id: &str,
        may_remove: impl Fn(&ClaimOwner) -> bool,
    ) -> Option<Replacement> {
        let stack = self.replacements.get_mut(id)?;
        let at = stack.iter().position(|held| may_remove(&held.owner))?;
        let removed = stack.remove(at);
        if stack.is_empty() {
            self.replacements.remove(id);
        }
        self.generation = self.generation.wrapping_add(1);
        Some(removed)
    }

    /// The replacement stack of `id`, the active one first.
    pub fn replacement_stack(&self, id: &str) -> &[Replacement] {
        self.replacements.get(id).map_or(&[], Vec::as_slice)
    }

    pub fn replacement(&self, id: &str) -> Option<&Replacement> {
        self.replacements.get(id).and_then(|stack| stack.first())
    }

    /// The call stats of surface `id`'s active replacement, once it has run.
    pub fn replacement_stats(&self, id: &str) -> Option<&CallStats> {
        let held = self.replacement(id)?;
        self.unregistered
            .get(&replacement_stats_key(id, &held.owner))
    }

    /// Drop the hooks and replacements whose function is gone from the
    /// callback table (a reload rebuilt it), and say each one that went.
    /// The definitions stay: they name slots, not functions.
    pub fn repair(&mut self, callbacks: &CallbackTable) -> Vec<String> {
        let mut out = Vec::new();
        let bad: Vec<(String, String, Vec<String>)> = self
            .hooks
            .iter()
            .flat_map(|(name, keys)| {
                keys.iter().map(move |(key, bucket)| {
                    (
                        name.clone(),
                        key.clone(),
                        bucket
                            .iter()
                            .filter(|entry| !callbacks.contains(&entry.callback))
                            .map(|entry| entry.callback.clone())
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        for (name, key, gone) in bad {
            for callback in gone {
                out.push(format!(
                    "hook {name} is left out: missing callback '{callback}'"
                ));
            }
            if let Some(bucket) = self
                .hooks
                .get_mut(&name)
                .and_then(|keys| keys.get_mut(&key))
            {
                bucket.retain(|entry| callbacks.contains(&entry.callback));
            }
        }
        self.hooks.retain(|_, keys| {
            keys.retain(|_, bucket| !bucket.is_empty());
            !keys.is_empty()
        });
        let bad: Vec<(String, ClaimOwner)> = self
            .replacements
            .iter()
            .flat_map(|(id, stack)| {
                stack
                    .iter()
                    .filter(|held| !callbacks.contains(&held.show))
                    .map(move |held| (id.clone(), held.owner.clone()))
            })
            .collect();
        for (id, owner) in bad {
            if let Some(stack) = self.replacements.get_mut(&id) {
                stack.retain(|held| held.owner != owner);
                if stack.is_empty() {
                    self.replacements.remove(&id);
                }
            }
            out.push(format!(
                "replacement of {id} by {} is left out: missing callback",
                owner.key()
            ));
        }
        if !out.is_empty() {
            self.generation = self.generation.wrapping_add(1);
        }
        out
    }

    // -- options and the cache --------------------------------------------

    /// The id a hook name or key interns to, settling one on first sight.
    /// Ids live as long as the registry, and no call allocates the strings
    /// of its cache key.
    pub fn intern(&mut self, name: &str) -> u32 {
        if let Some(id) = self.intern_ids.get(name) {
            return *id;
        }
        let id = u32::try_from(self.interned.len()).unwrap_or(u32::MAX);
        self.interned.push(name.to_string());
        self.intern_ids.insert(name.to_string(), id);
        id
    }

    pub fn cached(&mut self, key: &HookCacheKey) -> Option<Arc<RegistryKey>> {
        self.cache.get_mut(&key.name)?.get(key)
    }

    pub fn store(&mut self, key: HookCacheKey, value: Arc<RegistryKey>) {
        self.cache.entry(key.name).or_default().insert(key, value);
    }

    /// How many drawn results the cache holds, and how many one hook name
    /// holds: what the wrapper's tests pin the bounds on.
    pub fn cache_len(&self) -> usize {
        self.cache.values().map(|held| held.len()).sum()
    }

    pub fn cache_len_of(&self, hook: &str) -> usize {
        self.intern_ids
            .get(hook)
            .and_then(|id| self.cache.get(id))
            .map_or(0, |held| held.len())
    }

    /// How many opts bases were built. One per surface until the option
    /// patches or the hook generation move, whatever the call rate.
    pub fn opts_built(&self) -> u64 {
        self.opts_built
    }

    /// How many per-call copies of an opts base the wrapper handed out.
    /// Zero on the fast path, one per hook call otherwise.
    pub fn opts_copied(&self) -> u64 {
        self.opts_copied
    }

    /// How many times the wrapper hashed a vm. Zero on the fast path: a
    /// surface nobody hooked never walks its vm.
    pub fn hashed(&self) -> u64 {
        self.hashed
    }

    /// The surface's parked opts base, built by `build` only when the
    /// patches or the hook generation moved since it was parked. The parked
    /// table itself comes back: the caller that hands it to the built-in
    /// holds shipped code, which reads `ctx.opts` and never writes it.
    pub fn opts_base(
        &mut self,
        lua: &Lua,
        surface: &str,
        patch_gen: u64,
        build: impl FnOnce() -> mlua::Result<Table>,
    ) -> mlua::Result<Table> {
        let stale = !matches!(
            self.opts.get(surface),
            Some((known_patches, known_hooks, _))
                if *known_patches == patch_gen && *known_hooks == self.generation
        );
        if stale {
            let table = build()?;
            let parked = Arc::new(lua.create_registry_value(table)?);
            self.opts
                .insert(surface.to_string(), (patch_gen, self.generation, parked));
            self.opts_built += 1;
        }
        let (_, _, parked) = self
            .opts
            .get(surface)
            .expect("parked just above when it was not there");
        lua.registry_value::<Table>(parked)
    }

    /// The `ctx.opts` table of one hook call: a fresh copy of the surface's
    /// parked base, nested tables included, so a hook that writes to
    /// `ctx.opts` — or through it, to `ctx.opts.sub.x` — changes no other
    /// call and no later call of the base. The opts are config-sized; a
    /// table among them too large to copy is handed over as it is rather
    /// than refusing the call.
    pub fn opts_copy(
        &mut self,
        lua: &Lua,
        surface: &str,
        patch_gen: u64,
        build: impl FnOnce() -> mlua::Result<Table>,
    ) -> mlua::Result<Table> {
        let base = self.opts_base(lua, surface, patch_gen, build)?;
        self.opts_copied += 1;
        let out = lua.create_table()?;
        for pair in base.pairs::<Value, Value>() {
            let (key, value) = pair?;
            let copied = deep_copy_value(lua, &value).unwrap_or(value);
            out.raw_set(key, copied)?;
        }
        Ok(out)
    }

    /// The soft budgets of `rb.opt.ui.hooks`, in microseconds `(row, card)`,
    /// read from the config only when a patch landed since the last read:
    /// this runs on every hook call, and the option table is not the place
    /// to spend it.
    pub fn soft_budgets(
        &mut self,
        live: Option<&rb_lua::config::LiveOptions>,
        patch_gen: u64,
    ) -> (u64, u64) {
        if let Some((known, row, card)) = self.soft
            && known == patch_gen
        {
            return (row, card);
        }
        let (row, card) = read_soft_budgets(live);
        self.soft = Some((patch_gen, row, card));
        (row, card)
    }
}

fn millis(us: u64) -> u64 {
    us.div_ceil(1000)
}

/// The budgets out of the effective `ui.hooks` table, clamped.
fn read_soft_budgets(live: Option<&rb_lua::config::LiveOptions>) -> (u64, u64) {
    let mut row = 1_000;
    let mut card = 8_000;
    if let Some(hooks) = live.and_then(|live| live.option("ui.hooks")) {
        let read = |key: &str, fallback: u64| {
            hooks
                .get(key)
                .and_then(Json::as_u64)
                .map(|ms| ms.min(60_000))
                .unwrap_or(fallback)
        };
        row = read("budget_row_ms", 1) * 1_000;
        card = read("budget_card_ms", 8) * 1_000;
    }
    (row, card)
}

/// The message of an unknown hook name, with the nearest defined name as a
/// suggestion when one is close enough to be it.
fn unknown_hook_message(name: &str, known: &[String]) -> String {
    let mut message = format!("unknown hook {name:?}");
    if known.is_empty() {
        message.push_str(": no surface defines hooks yet");
    } else if let Some(near) = nearest_name(name, known) {
        message.push_str(&format!(" (did you mean {near:?}?)"));
    }
    message.push_str("; the hooks of each surface are listed in runtime/doc/surfaces.md");
    message
}

/// The closest of `known` to `want`, when one is close enough to suggest.
fn nearest_name<'a>(want: &str, known: &'a [String]) -> Option<&'a str> {
    let reach = (want.len() / 3).max(2);
    known
        .iter()
        .map(|name| (edit_distance(want, name), name.as_str()))
        .filter(|(distance, _)| *distance <= reach)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, name)| name)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    let mut row = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            row[j + 1] = (last[j + 1] + 1)
                .min(row[j] + 1)
                .min(last[j] + (ca != cb) as usize);
        }
        std::mem::swap(&mut last, &mut row);
    }
    last[b.len()]
}

// ---------------------------------------------------------------------------
// The wrapper
// ---------------------------------------------------------------------------

/// The wall-clock ceilings of the host budget, `(row, card)`.
fn ceilings(budget: &UiLuaBudget) -> (Duration, Duration) {
    (
        Duration::from_millis(budget.hook_row_ms),
        Duration::from_millis(budget.hook_card_ms),
    )
}

/// The frame at the bottom of every chain, which no step runs.
const BUILTIN: usize = usize::MAX;

/// What one run holds between its frames. The `default` closures the run
/// hands to Lua share it, so it stays locked only while a frame reads it,
/// never across a Lua call.
struct RunState {
    /// The hook this run draws, `surface.hook`: what `ctx.hook` hands a
    /// hook or a replacement, whatever frame is running.
    name: String,
    steps: Vec<ChainStep>,
    vm: Value,
    builtin: Option<Function>,
    opts: Table,
    width: u16,
    key: String,
    ceilings: (Duration, Duration),
    /// The built-in's own ceiling, of the class of the hook being called:
    /// the built-in at the bottom of a chain runs under a deadline like
    /// every hook above it.
    builtin_ceiling: Duration,
    /// Each frame's answer, memoized: a hook that calls `ctx.default` twice
    /// runs what is below once, and gets the same node both times. Frame
    /// `at`'s answer sits at `defaults[at]`, the built-in's at
    /// `defaults[steps.len()]`. The stored value is a copy, so a hook that
    /// decorates its `default` cannot corrupt the frame below.
    defaults: Vec<Option<mlua::Result<Parked>>>,
    /// Microseconds spent by the frames below the one running: charged to
    /// no hook but the one that called them.
    child_us: u64,
    /// Moved whenever a frame records a failure of its own. A frame that
    /// catches an error with the epoch it started under is the raiser; one
    /// that catches an error a lower frame already recorded — the error
    /// unwinding through its `ctx.default` — only passes it on, so a
    /// decorator is never disabled for a hook below it. (A hook that
    /// `pcall`s its `default` and then raises its own error misattributes
    /// that one error to the frame below; the corner is not worth the
    /// error-value plumbing a full fix needs.)
    raise_epoch: u64,
    /// Each finished frame: which, its own time (the children below
    /// subtracted), and its error. `BUILTIN` marks the built-in at the
    /// bottom.
    completed: Vec<FrameRecord>,
}

/// One finished frame of a run: which frame it was (a step index, or
/// `BUILTIN` for the built-in at the bottom), its own time in µs (the time
/// of the frames below it subtracted), and the error it raised itself, if
/// any.
type FrameRecord = (usize, u64, Option<String>);

/// One memoized answer of a frame: the value parked, and whether the memo
/// is the only one holding it. An isolated value is a copy some frame
/// already paid for — every serve copies it again, and the run's top one
/// moves into the cache whole. A value too large to copy parks as it is,
/// unisolated: each serve hands it out the same way, and it is never
/// cached, because a caller that decorates it would reach the memo itself.
#[derive(Clone)]
struct Parked {
    value: Value,
    isolated: bool,
}

fn lock_run(state: &Mutex<RunState>) -> std::sync::MutexGuard<'_, RunState> {
    // The state holds counters and frames between calls; a poison from a
    // panic in one frame does not make the rest unreadable.
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where frame `at`'s memo sits: one slot per step, the built-in last —
/// however deep the index that reaches it.
fn frame_slot(steps: usize, at: usize) -> usize {
    if at == BUILTIN || at >= steps {
        steps
    } else {
        at
    }
}

/// Build the `ctx` of frame `at`: the width, the key, the hook the run
/// draws, `opts`, and `default`, which runs the rest of the chain — nothing
/// at the bottom.
fn run_ctx(lua: &Lua, state: &Arc<Mutex<RunState>>, at: usize) -> mlua::Result<Table> {
    let guard = lock_run(state);
    let ctx = lua.create_table()?;
    ctx.set("width", guard.width)?;
    ctx.set("key", guard.key.clone())?;
    ctx.set("hook", guard.name.clone())?;
    ctx.set("opts", guard.opts.clone())?;
    drop(guard);
    let default = if at == BUILTIN {
        lua.create_function(|_, ()| Ok(Value::Nil))?
    } else {
        let state = state.clone();
        lua.create_function(move |lua, ()| run_from(&state, lua, at + 1))?
    };
    ctx.set("default", default)?;
    Ok(ctx)
}

/// The `src` tag the wrapper sets on a node, so a later `/inspect` can name
/// the hook that drew it. A plain value (a string, a number) carries none:
/// there is nothing to attach it to.
fn tag_src(value: &Value, who: &str) -> mlua::Result<()> {
    if let Value::Table(table) = value {
        table.raw_set("src", who)?;
    }
    Ok(())
}

/// Run the chain from frame `at` down, memoized: a frame that already ran
/// answers from its slot without running again. A hook that returns `nil`
/// (or nothing) falls to the next hook; `false` means "draw nothing"; any
/// other result stands, tagged with its hook. An error unwinds to the top,
/// which draws the built-in for this vm instead, uncached.
fn run_from(state: &Arc<Mutex<RunState>>, lua: &Lua, at: usize) -> mlua::Result<Value> {
    {
        let guard = lock_run(state);
        let slot = frame_slot(guard.steps.len(), at);
        if let Some(done) = &guard.defaults[slot] {
            return match done {
                // An isolated park serves a fresh copy, so a hook that
                // decorates the node cannot reach what the memo holds. An
                // unisolated one (a value too large to copy) is served as
                // it is: there is nothing to isolate.
                Ok(parked) => Ok(serve_parked(lua, parked)),
                Err(error) => Err(error.clone()),
            };
        }
    }
    let out = run_frame(state, lua, at);
    let mut guard = lock_run(state);
    let slot = frame_slot(guard.steps.len(), at);
    if guard.defaults[slot].is_none() {
        guard.defaults[slot] = Some(match &out {
            Ok(value) => Ok(park(lua, value)),
            Err(error) => Err(error.clone()),
        });
    }
    out
}

/// Park a frame's answer: a copy when the value has one, the value itself
/// when it does not. Parking a copy is what keeps the frame's own caller —
/// which decorates the original the moment it returns — off the memo.
fn park(lua: &Lua, value: &Value) -> Parked {
    match deep_copy_value(lua, value) {
        Some(copy) => Parked {
            value: copy,
            isolated: true,
        },
        None => Parked {
            value: value.clone(),
            isolated: false,
        },
    }
}

/// Serve a parked answer to a caller: a fresh copy when it is isolated
/// (a copy of a bounded copy cannot fail, but the value comes back as it
/// is rather than as an error if it ever does), the value itself when it
/// is not.
fn serve_parked(lua: &Lua, parked: &Parked) -> Value {
    if parked.isolated {
        deep_copy_value(lua, &parked.value).unwrap_or_else(|| parked.value.clone())
    } else {
        parked.value.clone()
    }
}

/// The deepest table a copied node walks. A node deeper than this cannot be
/// handed to two callers as separate tables.
const COPY_DEPTH: usize = 64;

// How many tables the wrapper's node copies allocated, for the tests that
// pin a call's copy budget. Only a table costs: a scalar parks as itself.
// Thread-local because the wrapper runs synchronously on the caller's
// thread: one test's delta cannot catch another test's copies.
#[cfg(test)]
thread_local! {
    pub(crate) static NODE_COPIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A fresh copy of a value, so no two callers share one table: a memoized
/// `default`, a cache entry and the caller of the wrapper each get their
/// own node to decorate or draw. Functions copy as the same function.
///
/// `None` when the value cannot be copied — nested deeper than
/// `COPY_DEPTH`, or holding more than `HASH_NODES` values. A value like
/// that is never an error in its own right: it draws as it is, uncached,
/// with nothing isolated.
pub(crate) fn deep_copy_value(lua: &Lua, value: &Value) -> Option<Value> {
    let mut nodes = 0usize;
    copy_into(lua, value, 0, &mut nodes)
}

fn copy_into(lua: &Lua, value: &Value, depth: usize, nodes: &mut usize) -> Option<Value> {
    *nodes += 1;
    if depth > COPY_DEPTH || *nodes > HASH_NODES {
        return None;
    }
    match value {
        Value::Table(table) => {
            let out = lua.create_table().ok()?;
            #[cfg(test)]
            NODE_COPIES.with(|count| count.set(count.get() + 1));
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair.ok()?;
                let copied = copy_into(lua, &value, depth + 1, nodes)?;
                out.raw_set(key, copied).ok()?;
            }
            Some(Value::Table(out))
        }
        other => Some(other.clone()),
    }
}

/// One frame of the chain, unmemoized. The `epoch` and `child_mark` the
/// frame starts under decide what it is blamed for: its own time only, and
/// only the error it raised itself.
fn run_frame(state: &Arc<Mutex<RunState>>, lua: &Lua, at: usize) -> mlua::Result<Value> {
    enum Frame {
        Builtin(Function, Value),
        Step(ChainStep, Value),
    }
    let (frame, child_mark, epoch_mark) = {
        let guard = lock_run(state);
        let marks = (guard.child_us, guard.raise_epoch);
        if at == BUILTIN || at >= guard.steps.len() {
            let Some(builtin) = guard.builtin.clone() else {
                return Ok(Value::Nil);
            };
            (Frame::Builtin(builtin, guard.vm.clone()), marks.0, marks.1)
        } else {
            (
                Frame::Step(guard.steps[at].clone(), guard.vm.clone()),
                marks.0,
                marks.1,
            )
        }
    };
    let ctx = run_ctx(lua, state, at)?;
    let start = Instant::now();
    let outcome = match &frame {
        // The built-in runs under the ceiling of its hook's class, like
        // every hook above it: a shipped built-in that loops must not hang
        // the frame that drew it. A deadline raised here is a failing
        // built-in — reported under the surface's name, drawing nothing.
        Frame::Builtin(function, vm) => {
            let ceiling = lock_run(state).builtin_ceiling;
            let call = || function.call::<Value>((vm.clone(), ctx));
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", call)
        }
        Frame::Step(step, vm) => {
            let ceiling = match step.class {
                HookClass::Row => lock_run(state).ceilings.0,
                HookClass::Card => lock_run(state).ceilings.1,
            };
            let call = || step.function.call::<Value>((vm.clone(), ctx));
            // The deadline raises "render budget exceeded" as a Lua error,
            // which unwinds here as the string it printed. The mlua error is
            // kept as it is, so its message can be read without the wrappers.
            rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", call)
        }
    };
    let us = frame_us(start);
    // The frame's own id: the built-in runs at whatever depth exhausts the
    // steps, but records as the sentinel the reporting knows.
    let frame_id = if matches!(frame, Frame::Builtin(..)) {
        BUILTIN
    } else {
        at
    };
    let mut guard = lock_run(state);
    let children = guard.child_us.saturating_sub(child_mark);
    // Everything below this frame ran inside its measured `us`, so its
    // completion sets what the parent sees — it does not add to it: the
    // frames below already added their time while it ran. Adding again
    // would count the deepest frames once per level above them, until a
    // deep outer hook's own time saturated to zero.
    guard.child_us = child_mark.saturating_add(us);
    match outcome {
        Ok(Value::Nil) => {
            guard
                .completed
                .push((frame_id, us.saturating_sub(children), None));
            drop(guard);
            // A hook that answers nothing falls to the next hook, and the
            // built-in below them all. The built-in itself has nothing
            // below it: its nil is the chain's end, not a decline, or an
            // opener that only asks for an effect and draws nothing would
            // fall through to itself without end.
            if matches!(frame, Frame::Step(..)) {
                run_from(state, lua, at + 1)
            } else {
                Ok(Value::Nil)
            }
        }
        Ok(out) => {
            guard
                .completed
                .push((frame_id, us.saturating_sub(children), None));
            drop(guard);
            if let Frame::Step(step, _) = &frame {
                tag_src(&out, &hook_identity(&step.name, &step.key, &step.owner))?;
            }
            Ok(out)
        }
        Err(error) => {
            // The raiser records the error and moves the epoch; a frame the
            // error merely unwound through records a plain call — it ran,
            // but the failure is not its. A deadline error is special:
            // deadlines nest earliest-wins, so it fires inside whichever
            // frame is running when the earliest ceiling passes — a hook
            // that spent most of its budget and then called `default` has
            // it raised in the frame below, which still had time of its
            // own. Such an error belongs to the frame whose own deadline
            // passed, which each frame can see for itself; the outermost
            // frame takes one no frame owns (a hook raising the deadline's
            // message itself), so no error goes uncounted.
            let own_ceiling = match &frame {
                Frame::Builtin(..) => guard.builtin_ceiling,
                Frame::Step(step, _) => match step.class {
                    HookClass::Row => guard.ceilings.0,
                    HookClass::Card => guard.ceilings.1,
                },
            };
            let owned =
                !is_deadline_error(&error) || at == 0 || Instant::now() >= start + own_ceiling;
            let mine = guard.raise_epoch == epoch_mark && owned;
            if mine {
                guard.raise_epoch += 1;
            }
            guard.completed.push((
                frame_id,
                us.saturating_sub(children),
                mine.then(|| hook_error_message(&error)),
            ));
            Err(error)
        }
    }
}

fn elapsed_us(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// What a chain frame is charged for the call it timed from `start`.
#[cfg(not(test))]
fn frame_us(start: Instant) -> u64 {
    elapsed_us(start)
}

/// A test may script what the next frames are charged, innermost first, so
/// an assertion on how time is split between frames compares numbers the
/// test chose, not microseconds a loaded machine measured. Unscripted, the
/// real clock.
#[cfg(test)]
fn frame_us(start: Instant) -> u64 {
    scripted_frame_us::next().unwrap_or_else(|| elapsed_us(start))
}

#[cfg(test)]
pub(crate) mod scripted_frame_us {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    thread_local! {
        static CHARGES: RefCell<VecDeque<u64>> = const { RefCell::new(VecDeque::new()) };
    }

    /// Charge the next frames these amounts (each counts the frames below
    /// it, as a measured call does), in the order the frames finish.
    pub(crate) fn set(charges: &[u64]) {
        CHARGES.with(|queue| *queue.borrow_mut() = charges.iter().copied().collect());
    }

    pub(super) fn next() -> Option<u64> {
        CHARGES.with(|queue| queue.borrow_mut().pop_front())
    }
}

/// The message of a hook's error: the plain text, without the traceback
/// mlua appends at its call boundary. A toast and a diagnostic hold one
/// line; where the error came from stays in the position the message keeps.
fn hook_error_message(error: &mlua::Error) -> String {
    let message = rb_lua::plain_message(error);
    match message.find("\nstack traceback:") {
        Some(at) => message[..at].to_string(),
        None => message,
    }
}

/// Whether an error is the deadline's, raised by `rb_lua::deadline` when a
/// frame's wall-clock ceiling passed. Such an error is blamed by whose
/// ceiling it was, not by which frame it unwound out of.
fn is_deadline_error(error: &mlua::Error) -> bool {
    hook_error_message(error).contains("render budget exceeded")
}

/// The shape of an error message, for the once-each dedup: digit runs and
/// hex addresses collapse to `#`, so "row 3 broke" and "row 99 broke" are
/// one report while "row 3 broke" and "row 3 went" stay two.
fn error_shape(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '0' && chars.peek() == Some(&'x') {
            chars.next();
            let hex = chars.peek().is_some_and(|h| h.is_ascii_hexdigit());
            if hex {
                while matches!(chars.peek(), Some(h) if h.is_ascii_hexdigit()) {
                    chars.next();
                }
                out.push('#');
            } else {
                out.push_str("0x");
            }
            continue;
        }
        if c.is_ascii_digit() {
            while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                chars.next();
            }
            out.push('#');
            continue;
        }
        out.push(c);
    }
    out
}

/// `ctx.opts`: the surface's declared defaults under the effective
/// `rb.opt.ui.<surface>`, with a parked function back where a function
/// option stands. A surface with no definition (`nil` defaults) draws its
/// options from the effective table alone.
fn opts_table(
    lua: &Lua,
    defaults: Option<&RegistryKey>,
    effective: Option<&Json>,
) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    if let Some(defaults) = defaults {
        let base = lua.registry_value::<Table>(defaults)?;
        for pair in base.pairs::<Value, Value>() {
            let (key, value) = pair?;
            out.raw_set(key, value)?;
        }
    }
    if let Some(Json::Object(map)) = effective {
        for (key, value) in map {
            out.raw_set(key.as_str(), opt_value_to_lua(lua, value)?)?;
        }
    }
    Ok(out)
}

pub(crate) fn opt_value_to_lua(lua: &Lua, value: &Json) -> mlua::Result<Value> {
    if let Some(marker) = value.as_str()
        && let Some(function) = rb_lua::config::take_function(lua, marker)
    {
        return Ok(Value::Function(function));
    }
    rb_lua::json::to_lua_plain(lua, value)
}

// ---------------------------------------------------------------------------
// Option functions
// ---------------------------------------------------------------------------

/// One step into a nested option value: a map's key or an array's place.
#[derive(Clone, Debug)]
enum OptPathStep {
    Key(String),
    At(usize),
}

impl OptPathStep {
    /// The step's word in a nested option function's identity:
    /// `<surface>.opt.<key>.a.0`.
    fn word(&self) -> String {
        match self {
            Self::Key(key) => key.clone(),
            Self::At(at) => at.to_string(),
        }
    }

    /// The step's key in the Lua table the value became (a JSON array's
    /// first item is Lua's index 1).
    fn lua_key(&self, lua: &Lua) -> mlua::Result<Value> {
        Ok(match self {
            Self::Key(key) => Value::String(lua.create_string(key.as_str())?),
            Self::At(at) => Value::Integer(i64::from(*at as u32) + 1),
        })
    }

    /// The field the step names of the JSON `value`, when it holds one.
    fn json_field<'a>(&self, value: &'a Json) -> Option<&'a Json> {
        match self {
            Self::Key(key) => value.get(key.as_str()),
            Self::At(at) => value.get(at),
        }
    }
}

/// How deep into a table option a function marker is still evaluated. A
/// marker nested deeper than this reads as the plain string it parked as.
const OPT_NESTED_DEPTH: usize = 4;

/// Every function marker nested in a table option, with its path from the
/// value's root, down to [`OPT_NESTED_DEPTH`] levels. The top level is not
/// here: a marker at the top is the option's own function, evaluated by
/// [`surface_opt`] as one value.
fn nested_option_functions(value: &Json) -> Vec<(Vec<OptPathStep>, String)> {
    fn walk(
        value: &Json,
        path: &mut Vec<OptPathStep>,
        depth: usize,
        out: &mut Vec<(Vec<OptPathStep>, String)>,
    ) {
        if depth >= OPT_NESTED_DEPTH {
            return;
        }
        let fields: Vec<(OptPathStep, &Json)> = match value {
            Json::Object(map) => map
                .iter()
                .map(|(key, field)| (OptPathStep::Key(key.clone()), field))
                .collect(),
            Json::Array(items) => items
                .iter()
                .enumerate()
                .map(|(at, field)| (OptPathStep::At(at), field))
                .collect(),
            _ => return,
        };
        for (step, field) in fields {
            match field {
                Json::String(marker) if rb_lua::config::is_function_marker_str(marker) => {
                    path.push(step);
                    out.push((path.clone(), marker.clone()));
                    path.pop();
                }
                Json::Object(_) | Json::Array(_) => {
                    path.push(step);
                    walk(field, path, depth + 1, out);
                    path.pop();
                }
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(value, &mut Vec::new(), 0, &mut out);
    out
}

/// The field `path` names of the JSON `value`.
fn json_at<'a>(value: &'a Json, path: &[OptPathStep]) -> Option<&'a Json> {
    let mut value = value;
    for step in path {
        value = step.json_field(value)?;
    }
    Some(value)
}

/// Write `value` at `path` in the Lua table the option's raw value became.
/// The plain conversion built every table along the path, so this only
/// walks and writes; a path that somehow is not there is left alone.
fn set_at(lua: &Lua, table: &Table, path: &[OptPathStep], value: Value) -> mlua::Result<()> {
    let mut holder = Value::Table(table.clone());
    for (at, step) in path.iter().enumerate() {
        let key = step.lua_key(lua)?;
        if at + 1 == path.len() {
            if let Value::Table(table) = &holder {
                table.raw_set(key, value)?;
            }
            return Ok(());
        }
        let next = match &holder {
            Value::Table(table) => table.raw_get::<Value>(key)?,
            _ => return Ok(()),
        };
        holder = next;
    }
    Ok(())
}

/// What one option read carries through the functions below: the surface
/// and the option key being read, the registries and the effective options
/// of the call, and the defaults of the surface's definition — the fallback
/// of a function on a surface no spec file backs.
struct OptionCall<'a> {
    registries: &'a UiRegistries,
    live: Option<&'a rb_lua::config::LiveOptions>,
    surface: &'a str,
    key: &'a str,
    spec_defaults: Option<&'a RegistryKey>,
}

/// Run one option function through the hook wrapper: timed, caught and
/// cached on the vm, with `default` as its built-in, so a failing function
/// falls back instead of erroring the draw. `identity` is its hook name —
/// `<surface>.opt.<key>` for the option's own function, the same with the
/// nested path after it for one inside a table — and its class `row`; the
/// option it reads is the `ctx.key` it sees.
fn run_option_function(
    lua: &Lua,
    call: &OptionCall<'_>,
    identity: &str,
    function: Function,
    vm: Value,
    default: Value,
) -> mlua::Result<Value> {
    let OptionCall {
        registries,
        live,
        surface,
        key,
        spec_defaults,
    } = *call;
    if registries
        .surfaces
        .lock()
        .map_err(poisoned)?
        .unregistered_disabled(&stats_key(identity, &ClaimOwner::Host))
    {
        return Ok(default);
    }
    let step = ChainStep {
        name: identity.to_string(),
        key: "*".to_string(),
        owner: ClaimOwner::Host,
        class: HookClass::Row,
        wildcard: false,
        seq: 0,
        stats_key: Some(stats_key(identity, &ClaimOwner::Host)),
        function,
    };
    let (row_us, card_us, cache_key, opts) = {
        let mut surfaces = registries.surfaces.lock().map_err(poisoned)?;
        let patch_gen = live.map_or(0, |live| live.patch_generation());
        let (row_us, card_us) = surfaces.soft_budgets(live, patch_gen);
        let hl = registries.themes.lock().map_err(poisoned)?.generation();
        surfaces.hashed += 1;
        let cache_key = vm_hash(&vm).map(|vm| HookCacheKey {
            name: surfaces.intern(identity),
            key: surfaces.intern("*"),
            vm,
            width: 0,
            hl,
            options: patch_gen,
            hooks: surfaces.generation(),
            // An option function has no replacement to bypass: the option's
            // value is the built-in it wraps.
            bypassed: false,
        });
        if let Some(cache_key) = &cache_key
            && let Some(cached) = surfaces.cached(cache_key)
        {
            return cached_node(lua, &cached);
        }
        let live = live.cloned();
        let path = format!("ui.{surface}");
        let opts = surfaces.opts_copy(lua, surface, patch_gen, || {
            let effective = live.as_ref().and_then(|live| live.option(&path));
            opts_table(lua, spec_defaults, effective.as_ref())
        })?;
        (row_us, card_us, cache_key, opts)
    };
    let fallback = {
        let default = default.clone();
        lua.create_function(move |_, ()| Ok(default.clone()))?
    };
    let ceilings = {
        let budget = registries.budget.lock().map_err(poisoned)?;
        ceilings(&budget)
    };
    let state = Arc::new(Mutex::new(RunState {
        name: identity.to_string(),
        defaults: vec![None, None],
        steps: vec![step],
        vm,
        builtin: Some(fallback),
        opts,
        width: 0,
        key: key.to_string(),
        ceilings,
        // The fallback built-in returns a parked value: it cannot loop, but
        // it runs under the row ceiling like everything else in the run.
        builtin_ceiling: ceilings.0,
        child_us: 0,
        raise_epoch: 0,
        completed: Vec::new(),
    }));
    let outcome = run_from(&state, lua, 0);
    finish_call(lua, registries, &state, outcome, cache_key, row_us, card_us)
}

/// A table option that holds functions nested inside it (`titles.model`):
/// each one runs through the wrapper a top-level option function does, with
/// the default at its own path as its built-in, and its answer replaces the
/// marker in the table the rest of the value became. A function that fails
/// yields the default for its entry and never raises; an entry that is not
/// a function is handed over as it stands. `file_default` is the spec
/// file's default of the whole option, where each entry's fallback is read.
fn nested_option_value(
    lua: &Lua,
    call: &OptionCall<'_>,
    vm: Value,
    value: &Json,
    markers: &[(Vec<OptPathStep>, String)],
    file_default: Option<&Json>,
) -> mlua::Result<Value> {
    let out = rb_lua::json::to_lua_plain(lua, value)?;
    let Value::Table(table) = out else {
        return Ok(out);
    };
    for (path, marker) in markers {
        let Some(function) = rb_lua::config::take_function(lua, marker) else {
            continue;
        };
        let joined = path
            .iter()
            .map(|step| step.word())
            .collect::<Vec<_>>()
            .join(".");
        let identity = format!("{}.opt.{}.{}", call.surface, call.key, joined);
        // The fallback: the file's default at the path, then the
        // definition's, then nil.
        let default = match file_default.and_then(|default| json_at(default, path)) {
            Some(value) => opt_value_to_lua(lua, value)?,
            None => match call.spec_defaults {
                Some(defaults) => declared_default_at(lua, defaults, call.key, path)?,
                None => Value::Nil,
            },
        };
        let answer = run_option_function(lua, call, &identity, function, vm.clone(), default)?;
        set_at(lua, &table, path, answer)?;
    }
    Ok(Value::Table(table))
}

/// The definition's declared default for `key`, walked to `path`: the
/// fallback of a nested option function on a surface no spec file backs.
fn declared_default_at(
    lua: &Lua,
    defaults: &RegistryKey,
    key: &str,
    path: &[OptPathStep],
) -> mlua::Result<Value> {
    let mut value = lua
        .registry_value::<Table>(defaults)?
        .raw_get::<Value>(key)?;
    for step in path {
        let Value::Table(table) = value else {
            return Ok(Value::Nil);
        };
        value = table.raw_get::<Value>(step.lua_key(lua)?)?;
    }
    Ok(value)
}

/// Run one hook chain to its built-in. This is the one wrapper every hook
/// call goes through: it resolves the chain for `(name, key)`, caches on the
/// contract's key, times and catches each call, and reports what the
/// registry says. An error draws the built-in's result, uncached, so the
/// next change of the vm retries the hook. A replacement installed on the
/// hook's surface answers instead: its `show` draws the whole surface, with
/// the built-in as its `default`, and its own failures fall back to the
/// chain it replaced.
///
/// A call with no hook and no replacement — the common case, on surfaces
/// nobody restyled — takes a fast path: the built-in alone draws, with a
/// bare ctx, nothing timed and nothing cached.
pub fn call_hook(
    lua: &Lua,
    registries: &UiRegistries,
    name: &str,
    key: &str,
    vm: Value,
    builtin: Option<Function>,
    width: u16,
) -> mlua::Result<Value> {
    let _depth = HookDepth::enter(name)?;
    call_hook_inner(lua, registries, name, key, vm, builtin, width)
}

thread_local! {
    static BYPASSED_SURFACE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Run `call` with the replacement of `surface` left out of every hook call
/// it makes: the caller draws the built-in card itself (a replacement that
/// handed one card back), and the replacement must not run in front of it.
pub fn without_replacement<T>(surface: &str, call: impl FnOnce() -> T) -> T {
    let before = BYPASSED_SURFACE.with(|slot| slot.replace(Some(surface.to_string())));
    let out = call();
    BYPASSED_SURFACE.with(|slot| *slot.borrow_mut() = before);
    out
}

fn replacement_bypassed(surface: &str) -> bool {
    BYPASSED_SURFACE.with(|slot| slot.borrow().as_deref() == Some(surface))
}

/// How many calls of one hook may be on the stack at once, and how many
/// hook calls of any name. A hook that opens its own surface again, directly
/// or through another surface, is a loop: the call past the limit raises one
/// Lua error naming the hook, instead of recursing into the C stack limit.
const MAX_HOOK_DEPTH: u32 = 4;
const MAX_TOTAL_HOOK_DEPTH: u32 = 24;

thread_local! {
    static HOOK_DEPTH: std::cell::RefCell<(std::collections::HashMap<String, u32>, u32, bool)> =
        std::cell::RefCell::new((std::collections::HashMap::new(), 0, false));
}

/// A live `call_hook` on this thread's stack.
struct HookDepth {
    name: String,
}

impl HookDepth {
    fn enter(name: &str) -> mlua::Result<Self> {
        HOOK_DEPTH.with(|cell| {
            let mut state = cell.borrow_mut();
            let (by_name, total, tripped) = &mut *state;
            let own = by_name.get(name).copied().unwrap_or(0);
            if own >= MAX_HOOK_DEPTH || *total >= MAX_TOTAL_HOOK_DEPTH {
                *tripped = true;
                return Err(mlua::Error::RuntimeError(format!(
                    "hook {name} re-entered itself more than {MAX_HOOK_DEPTH} deep (a hook or replacement that calls its own surface again)"
                )));
            }
            *by_name.entry(name.to_string()).or_insert(0) += 1;
            *total += 1;
            Ok(Self {
                name: name.to_string(),
            })
        })
    }
}

impl Drop for HookDepth {
    fn drop(&mut self) {
        HOOK_DEPTH.with(|cell| {
            let mut state = cell.borrow_mut();
            let (by_name, total, tripped) = &mut *state;
            if let Some(count) = by_name.get_mut(&self.name) {
                *count -= 1;
                if *count == 0 {
                    by_name.remove(&self.name);
                }
            }
            *total -= 1;
            if *total == 0 {
                *tripped = false;
            }
        });
    }
}

/// Whether a re-entry loop was cut on this stack and the call being
/// finished is not the outermost: it hands the error up instead of falling
/// back, so the outermost call falls back once and the built-in does not run
/// once per level.
fn unwinding_a_loop() -> bool {
    HOOK_DEPTH.with(|cell| {
        let state = cell.borrow();
        state.2 && state.1 > 1
    })
}

fn call_hook_inner(
    lua: &Lua,
    registries: &UiRegistries,
    name: &str,
    key: &str,
    vm: Value,
    builtin: Option<Function>,
    width: u16,
) -> mlua::Result<Value> {
    let key = if key.is_empty() { "*" } else { key };
    // The first question, before anything else: is there anything to run at
    // all? One lock, two `&str` lookups of the hooks a surface holds, one
    // lookup of its replacement — no chain, no hashing, no opts copy. A
    // surface nobody hooked draws through its built-in and pays for nothing
    // else. The probe is conservative: a hook the chain would leave out
    // (disabled, its callback gone) or a replacement nobody may run still
    // takes the slow path, which decides again.
    let fast = {
        let mut surfaces = registries.surfaces.lock().map_err(poisoned)?;
        let Some((spec, decl)) = surfaces.hook_decl(name) else {
            return Err(mlua::Error::RuntimeError(unknown_hook_message(
                name,
                &surfaces.known_hook_names(),
            )));
        };
        if !surfaces.chain_empty(name, key)
            || (surfaces.replacement(&spec.id).is_some() && !replacement_bypassed(&spec.id))
        {
            None
        } else {
            let (surface, defaults, class) = (spec.id.clone(), spec.defaults.clone(), decl.class);
            let live = rb_lua::config::LiveOptions::of(lua);
            let patch_gen = live.as_ref().map_or(0, |live| live.patch_generation());
            Some((
                class,
                surfaces.opts_base(lua, &surface, patch_gen, || {
                    let effective = live
                        .as_ref()
                        .and_then(|live| live.option(&format!("ui.{surface}")));
                    opts_table(lua, Some(&defaults), effective.as_ref())
                }),
            ))
        }
    };
    if let Some((class, opts)) = fast {
        return call_builtin_only(
            lua,
            registries,
            BuiltinCall {
                name,
                key,
                vm,
                builtin,
                width,
                opts: opts?,
                class,
            },
        );
    }
    let (steps, replacements, cache_key, opts, row_us, card_us, class) = {
        let callbacks = registries.callbacks.lock().map_err(poisoned)?;
        let mut surfaces = registries.surfaces.lock().map_err(poisoned)?;
        let Some((spec, decl)) = surfaces.hook_decl(name) else {
            return Err(mlua::Error::RuntimeError(unknown_hook_message(
                name,
                &surfaces.known_hook_names(),
            )));
        };
        let class = decl.class;
        let cacheable = decl.cache;
        let (surface, defaults) = (spec.id.clone(), spec.defaults.clone());
        let live = rb_lua::config::LiveOptions::of(lua);
        let patch_gen = live.as_ref().map_or(0, |live| live.patch_generation());
        let (row_us, card_us) = surfaces.soft_budgets(live.as_ref(), patch_gen);
        // The replacement stack takes the surface over: each entry that is
        // not disabled runs before the hooks, the active one first, so a
        // `show` that delegates can call what it replaced through
        // `ctx.default`, and one that fails falls back to the next — down to
        // the shipped built-in at the host rank. A call under
        // `without_replacement` leaves the whole stack out.
        let bypassed = replacement_bypassed(&surface);
        let replacements = surfaces
            .replacement_stack(&surface)
            .iter()
            .filter(|_| !bypassed)
            .filter(|held| {
                !surfaces.unregistered_disabled(&replacement_stats_key(&surface, &held.owner))
            })
            .filter_map(|held| {
                callbacks
                    .function(lua, &held.show)
                    .ok()
                    .flatten()
                    .map(|show| (surface.clone(), held.owner.clone(), show))
            })
            .collect::<Vec<_>>();
        let steps = surfaces.chain(name, key, lua, &callbacks);
        // The vm's hash gates the whole cache: a vm that cannot stand for a
        // key draws uncached rather than erroring.
        surfaces.hashed += 1;
        let hl = registries.themes.lock().map_err(poisoned)?.generation();
        let cache_key = vm_hash(&vm).filter(|_| cacheable).map(|vm| HookCacheKey {
            name: surfaces.intern(name),
            key: surfaces.intern(key),
            vm,
            width,
            hl,
            options: patch_gen,
            hooks: surfaces.generation(),
            bypassed,
        });
        if let Some(cache_key) = &cache_key
            && let Some(cached) = surfaces.cached(cache_key)
        {
            return cached_node(lua, &cached);
        }
        let opts = surfaces.opts_copy(lua, &surface, patch_gen, || {
            let effective = live
                .as_ref()
                .and_then(|live| live.option(&format!("ui.{surface}")));
            opts_table(lua, Some(&defaults), effective.as_ref())
        })?;
        (steps, replacements, cache_key, opts, row_us, card_us, class)
    };
    // Nothing to time, cache or blame after all — every hook the probe saw
    // was left out of the chain — so the built-in alone draws, with its
    // failure reported under the surface's name.
    if steps.is_empty() && replacements.is_empty() {
        return call_builtin_only(
            lua,
            registries,
            BuiltinCall {
                name,
                key,
                vm,
                builtin,
                width,
                opts,
                class,
            },
        );
    }
    let mut steps = steps;
    for (at, (surface, owner, show)) in replacements.into_iter().enumerate() {
        let stats = replacement_stats_key(&surface, &owner);
        steps.insert(
            at,
            ChainStep {
                name: surface,
                key: key.to_string(),
                owner,
                class: HookClass::Card,
                wildcard: false,
                seq: 0,
                stats_key: Some(stats),
                function: show,
            },
        );
    }
    let ceilings = {
        let budget = registries.budget.lock().map_err(poisoned)?;
        ceilings(&budget)
    };
    let builtin_ceiling = match class {
        HookClass::Row => ceilings.0,
        HookClass::Card => ceilings.1,
    };
    let state = Arc::new(Mutex::new(RunState {
        name: name.to_string(),
        defaults: vec![None; steps.len() + 1],
        steps,
        vm,
        builtin,
        opts,
        width,
        key: key.to_string(),
        ceilings,
        builtin_ceiling,
        child_us: 0,
        raise_epoch: 0,
        completed: Vec::new(),
    }));
    let outcome = run_from(&state, lua, 0);
    finish_call(lua, registries, &state, outcome, cache_key, row_us, card_us)
}

/// What the fast path of the wrapper calls the built-in with: the parts of
/// the call the built-in itself sees.
struct BuiltinCall<'a> {
    name: &'a str,
    key: &'a str,
    vm: Value,
    builtin: Option<Function>,
    width: u16,
    opts: Table,
    class: HookClass,
}

/// The fast path of the wrapper: no hook, no replacement, so the built-in
/// alone draws with a bare ctx — no run state, no timing, nothing cached.
/// It still runs under the wall-clock ceiling of its hook's class, like the
/// built-in at the bottom of a chain: a shipped built-in that loops must
/// not hang the frame that drew it. Its own failure — raised or a deadline
/// — is reported under the surface's name and draws nothing.
fn call_builtin_only(
    lua: &Lua,
    registries: &UiRegistries,
    call: BuiltinCall<'_>,
) -> mlua::Result<Value> {
    let BuiltinCall {
        name,
        key,
        vm,
        builtin,
        width,
        opts,
        class,
    } = call;
    let Some(builtin) = builtin else {
        return Ok(Value::Nil);
    };
    let ceiling = {
        let budget = registries.budget.lock().map_err(poisoned)?;
        let ceilings = ceilings(&budget);
        match class {
            HookClass::Row => ceilings.0,
            HookClass::Card => ceilings.1,
        }
    };
    let ctx = lua.create_table()?;
    ctx.set("width", width)?;
    ctx.set("key", key)?;
    ctx.set("hook", name)?;
    ctx.set("opts", opts)?;
    let start = Instant::now();
    let call = || builtin.call::<Value>((vm, ctx));
    match rb_lua::deadline::with_deadline(lua, start + ceiling, "render budget exceeded", call) {
        Ok(out) => Ok(out),
        Err(error) => {
            let call = FinishedCall {
                us: elapsed_us(start),
                budget_us: u64::MAX,
                error: Some(&hook_error_message(&error)),
            };
            let notices = registries
                .surfaces
                .lock()
                .map_err(poisoned)?
                .record_builtin(name, call, Instant::now());
            for notice in notices {
                deliver_notice(registries, &notice);
            }
            Ok(Value::Nil)
        }
    }
}

/// A cache entry handed to its caller: a fresh deep copy, so the caller
/// that decorates its node cannot corrupt what the next hit returns. Every
/// entry was copied on its way in, so the copy cannot fail — but a value
/// that somehow cannot be copied is served as it is, never as an error.
fn cached_node(lua: &Lua, cached: &RegistryKey) -> mlua::Result<Value> {
    let parked = lua.registry_value::<Value>(cached)?;
    Ok(deep_copy_value(lua, &parked).unwrap_or(parked))
}

/// The shared tail of a run: report its finished frames, park a success in
/// the cache, and when it failed draw what stands below the failure — the
/// frames that already ran answer from their memo — with nothing at all
/// when the built-in at the bottom is what failed. The fallback result is
/// uncached: the next change of the vm retries what failed. A run whose vm
/// could not stand for a cache key does not touch the cache at all.
fn finish_call(
    lua: &Lua,
    registries: &UiRegistries,
    state: &Arc<Mutex<RunState>>,
    outcome: mlua::Result<Value>,
    cache_key: Option<HookCacheKey>,
    row_us: u64,
    card_us: u64,
) -> mlua::Result<Value> {
    let (completed, builtin_failed, fallback) = finish_run(state, &outcome);
    report_steps(registries, state, &completed, row_us, card_us);
    match outcome {
        Ok(out) => {
            if let Some(cache_key) = cache_key {
                // The run's top memo slot already holds a pristine copy of
                // `out` — parking it cost one copy when its frame finished —
                // and the memo dies with the run, so the cache takes that
                // copy whole: storing adds no second walk of the node. A
                // value that could not be copied parks unisolated and is
                // never cached: it draws as it is, and the next change of
                // the vm draws it again.
                let top = {
                    let mut guard = lock_run(state);
                    guard.defaults.first_mut().and_then(|slot| slot.take())
                };
                if let Some(Ok(parked)) = top
                    && parked.isolated
                {
                    let parked = Arc::new(lua.create_registry_value(parked.value)?);
                    registries
                        .surfaces
                        .lock()
                        .map_err(poisoned)?
                        .store(cache_key, parked);
                }
            }
            Ok(out)
        }
        Err(_) if builtin_failed => Ok(Value::Nil),
        Err(error) if unwinding_a_loop() => Err(error),
        Err(_) => {
            let outcome = run_from(state, lua, fallback);
            let (completed, _, _) = finish_run(state, &outcome);
            report_steps(registries, state, &completed, row_us, card_us);
            Ok(outcome.unwrap_or(Value::Nil))
        }
    }
}

/// Take the run's finished frames: whether the built-in at the bottom
/// failed (so the error path must not draw it again), and where a failed
/// run falls back to — below the deepest frame that recorded an error, so
/// the frames that did not fail still draw.
fn finish_run(
    state: &Arc<Mutex<RunState>>,
    outcome: &mlua::Result<Value>,
) -> (Vec<FrameRecord>, bool, usize) {
    let mut guard = lock_run(state);
    let builtin_failed = outcome.is_err()
        && guard
            .completed
            .iter()
            .any(|(at, _, error)| *at == BUILTIN && error.is_some());
    let fallback = guard
        .completed
        .iter()
        .rposition(|(_, _, error)| error.is_some())
        .and_then(|at| guard.completed.get(at).map(|(frame, _, _)| *frame))
        .filter(|frame| *frame != BUILTIN)
        .map_or(guard.steps.len(), |frame| frame + 1);
    (
        std::mem::take(&mut guard.completed),
        builtin_failed,
        fallback,
    )
}

/// Record the finished frames of a run and deliver what the registry wants
/// said out loud. The built-in at the bottom is not a hook: its failures
/// are reported under the surface's own name, once per distinct error, and
/// never disable it — without the built-in nothing of the surface draws.
fn report_steps(
    registries: &UiRegistries,
    state: &Arc<Mutex<RunState>>,
    completed: &[FrameRecord],
    row_us: u64,
    card_us: u64,
) {
    let now = Instant::now();
    let mut notices = Vec::new();
    {
        let mut surfaces = registries
            .surfaces
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (at, us, error) in completed {
            let guard = lock_run(state);
            if *at == BUILTIN {
                let call = FinishedCall {
                    us: *us,
                    budget_us: u64::MAX,
                    error: error.as_deref(),
                };
                notices.extend(surfaces.record_builtin(&guard.name, call, now));
                continue;
            }
            let Some(step) = guard.steps.get(*at) else {
                continue;
            };
            let budget = step.budget_us(row_us, card_us);
            let call = FinishedCall {
                us: *us,
                budget_us: budget,
                error: error.as_deref(),
            };
            // A registered hook records through its entry; a callable that
            // is not one (an option function, a replacement) has its own
            // accounting, keyed by its identity and owner.
            let recorded = match &step.stats_key {
                Some(key) => {
                    let identity = hook_identity(&step.name, &step.key, &step.owner);
                    surfaces.record_unregistered(key, &identity, call, now)
                }
                None => surfaces.record_call(&step.name, &step.key, &step.owner, call, now),
            };
            notices.extend(recorded);
        }
    }
    for notice in notices {
        deliver_notice(registries, &notice);
    }
}

/// An option value of a surface, `rb.ui.surface.opt(surface, key, vm)`.
/// A shipped surface's options are its spec file under
/// `runtime/ui/options/` (`rb.opt.ui.<surface>`): the effective table —
/// the file's defaults with the user's patches over them — answers first,
/// and a spec option may hold a function in place of its declared type —
/// at the top level or nested in the table the option takes — which runs
/// through the same wrapper — timed, caught, cached on the vm — with the
/// default at its place as its built-in, so a failing option function
/// falls back rather than erroring the draw. A surface with no file (a
/// demo surface defined with `rb.ui.surface.define`) has the defaults its
/// definition declared and nothing a file could patch.
pub fn surface_opt(
    lua: &Lua,
    registries: &UiRegistries,
    surface: &str,
    key: &str,
    vm: Value,
) -> mlua::Result<Value> {
    let live = rb_lua::config::LiveOptions::of(lua);
    let path = format!("ui.{surface}");
    let registered = live.as_ref().is_some_and(|live| live.has_option(&path));
    let raw = live.as_ref().and_then(|live| live.option_key(&path, key));
    let spec = {
        let surfaces = registries.surfaces.lock().map_err(poisoned)?;
        let spec = surfaces.surface(surface).cloned();
        if spec.is_none() && !registered {
            let mut known = surfaces.surface_ids();
            for id in SURFACE_IDS {
                if live
                    .as_ref()
                    .is_some_and(|live| live.has_option(&format!("ui.{id}")))
                    && !known.iter().any(|name| name == id)
                {
                    known.push(id.to_string());
                }
            }
            return Err(mlua::Error::RuntimeError(format!(
                "unknown surface {surface:?}; the surfaces standing are {}",
                known.join(", ")
            )));
        }
        spec
    };
    let spec_defaults = spec.as_ref().map(|spec| spec.defaults.as_ref());
    // The file's default of the whole key: the authority for a shipped
    // surface's options, and the place a nested function's fallback is read
    // from. The definition's declared default stands in for a surface no
    // file backs.
    let file_default = live
        .as_ref()
        .and_then(|live| live.option_default(&path))
        .and_then(|map| map.get(key).cloned());
    // The value a missing key falls back to: the file's default first, then
    // the definition's declared default, then nil.
    let fallback_value = || -> mlua::Result<Value> {
        if let Some(value) = file_default.as_ref() {
            return opt_value_to_lua(lua, value);
        }
        if let Some(defaults) = spec_defaults {
            return lua.registry_value::<Table>(defaults)?.raw_get::<Value>(key);
        }
        Ok(Value::Nil)
    };
    let function = raw.as_ref().and_then(|value| match value {
        Json::String(marker) => rb_lua::config::take_function(lua, marker),
        _ => None,
    });
    let Some(function) = function else {
        // A table the option takes may hold functions nested inside it: a
        // title per picker id, a column set per picker id. Each one runs
        // like the option's own function, and the table answers with every
        // marker replaced by its result.
        if let Some(value) = raw
            .as_ref()
            .filter(|value| matches!(value, Json::Object(_) | Json::Array(_)))
        {
            let markers = nested_option_functions(value);
            if !markers.is_empty() {
                let call = OptionCall {
                    registries,
                    live: live.as_ref(),
                    surface,
                    key,
                    spec_defaults,
                };
                return nested_option_value(lua, &call, vm, value, &markers, file_default.as_ref());
            }
        }
        return match raw.as_ref() {
            Some(value) => opt_value_to_lua(lua, value),
            None => fallback_value(),
        };
    };
    let default = fallback_value()?;
    // The option function is a hook of the surface in every way but its
    // registration: its identity is `<surface>.opt.<key>`, its class `row`.
    let call = OptionCall {
        registries,
        live: live.as_ref(),
        surface,
        key,
        spec_defaults,
    };
    run_option_function(
        lua,
        &call,
        &format!("{surface}.opt.{key}"),
        function,
        vm,
        default,
    )
}

/// A notice of the wrapper reaches the user through the messages layer: a
/// toast the runtime hands to the msg layer's claim, as `rb.ui.notify`
/// does. An error also lands in the UI's diagnostics, which `rustbucket health`
/// and the session's notices show.
fn deliver_notice(registries: &UiRegistries, notice: &CallNotice) {
    if notice.error
        && let Ok(mut diagnostics) = registries.diagnostics.lock()
    {
        diagnostics.push(crate::diagnostics::UiDiagnostic {
            kind: crate::diagnostics::UiDiagnosticKind::CallbackError,
            severity: crate::diagnostics::UiDiagnosticSeverity::Error,
            message: notice.message.clone(),
            source: Some("ui.hook".to_string()),
            registry_id: None,
        });
    }
    registries
        .effects
        .push(crate::lua::UiEffect::Notify(crate::lua::Toast {
            text: notice.message.clone(),
            level: if notice.error {
                crate::lua::ToastLevel::Error
            } else {
                crate::lua::ToastLevel::Warn
            },
            timeout_ms: crate::lua::DEFAULT_TOAST_MS,
            desktop: false,
            source: "ui.hook".to_string(),
        }));
}

// ---------------------------------------------------------------------------
// The vm hash
// ---------------------------------------------------------------------------

/// The deepest table the vm hash walks. A vm that nests deeper — a cycle
/// reaches this — cannot stand for a cache key.
const HASH_DEPTH: usize = 48;
/// The most values the vm hash walks: a vm is data for drawing, not a graph
/// with sharing.
const HASH_NODES: usize = 100_000;

/// A stable hash of a vm value, or `None` when the vm cannot stand for a
/// cache key: a table with a metatable (a proxy draws what it shows, not
/// what it holds), one too deep, too large or cyclic to walk. `None` means
/// the call runs uncached — it never refuses to draw. Tables hash by their
/// contents in sorted key order, so two vms that draw the same thing share
/// one cache entry whatever order their fields were written in. Functions,
/// threads and userdata hash as their type only: a vm that holds one
/// changed only which function it points at, which is not worth a cache
/// break.
///
/// A vm whose top table carries a `_rev` field hashes that scalar together
/// with its `id`: the surface says when its vm moved, the id says which vm
/// moved, and a vm too big to walk stays cheap. A `_rev` without an `id`
/// stands for nothing — two different vms both at revision 1 are two draws —
/// so the full walk runs instead. Vms must be plain tables — the fields the
/// wrapper reads and the hash walks are the raw ones.
pub fn vm_hash(value: &Value) -> Option<u64> {
    // The surface's own revision stands for the vm, pinned to its identity.
    if let Value::Table(table) = value
        && table.metatable().is_none()
    {
        let rev = table.raw_get::<Value>("_rev").ok()?;
        if !matches!(rev, Value::Nil) {
            let id = table.raw_get::<Value>("id").ok()?;
            if !matches!(id, Value::Nil) {
                let mut hasher = DefaultHasher::new();
                hasher.write_u8(12);
                hash_into(&id, &mut hasher, 1, &mut 0).ok()?;
                hasher.write_u8(13);
                hash_into(&rev, &mut hasher, 1, &mut 0).ok()?;
                return Some(hasher.finish());
            }
        }
    }
    let mut hasher = DefaultHasher::new();
    let mut nodes = 0usize;
    hash_into(value, &mut hasher, 0, &mut nodes).ok()?;
    Some(hasher.finish())
}

fn hash_into(
    value: &Value,
    hasher: &mut DefaultHasher,
    depth: usize,
    nodes: &mut usize,
) -> mlua::Result<()> {
    if depth > HASH_DEPTH {
        return Err(uncacheable_vm());
    }
    *nodes += 1;
    if *nodes > HASH_NODES {
        return Err(uncacheable_vm());
    }
    match value {
        Value::Nil => hasher.write_u8(0),
        Value::Boolean(b) => {
            hasher.write_u8(1);
            hasher.write_u8(u8::from(*b));
        }
        Value::Integer(n) => {
            hasher.write_u8(2);
            hasher.write_i64(*n);
        }
        Value::Number(n) => {
            hasher.write_u8(3);
            hasher.write_u64(n.to_bits());
        }
        Value::String(s) => {
            hasher.write_u8(4);
            hasher.write(&s.as_bytes());
        }
        Value::Function(_) => hasher.write_u8(5),
        Value::Thread(_) => hasher.write_u8(6),
        Value::UserData(_) => hasher.write_u8(7),
        Value::LightUserData(_) => hasher.write_u8(8),
        Value::Other(_) => hasher.write_u8(11),
        Value::Error(e) => {
            hasher.write_u8(9);
            hasher.write(e.to_string().as_bytes());
        }
        Value::Table(table) => {
            // A table with a metatable draws through it: the hash must not
            // pretend the proxy is the plain table it holds.
            if table.metatable().is_some() {
                return Err(uncacheable_vm());
            }
            hasher.write_u8(10);
            let mut pairs = Vec::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                let mut part = DefaultHasher::new();
                hash_into(&key, &mut part, depth + 1, nodes)?;
                let key = part.finish();
                let mut part = DefaultHasher::new();
                hash_into(&value, &mut part, depth + 1, nodes)?;
                pairs.push((key, part.finish()));
            }
            pairs.sort();
            for (key, value) in pairs {
                hasher.write_u64(key);
                hasher.write_u64(value);
            }
        }
    }
    Ok(())
}

/// The error that marks a vm as uncacheable. It unwinds no further than
/// [`vm_hash`], which turns it into `None`.
fn uncacheable_vm() -> mlua::Error {
    mlua::Error::RuntimeError("the vm cannot stand for a cache key".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cache_is_bounded_per_hook_and_lru_and_one_hook_spares_another() {
        let mut registry = SurfaceRegistry::default();
        let lua = Lua::new();
        let call = registry.intern("tool.call");
        let other = registry.intern("demo.row");
        assert_eq!(
            registry.intern("tool.call"),
            call,
            "interning settles one id"
        );
        let key = |name: u32, n: u64| HookCacheKey {
            name,
            key: 0,
            vm: n,
            width: 80,
            hl: 0,
            options: 0,
            hooks: 0,
            bypassed: false,
        };
        let slot =
            |lua: &Lua, n: i64| Arc::new(lua.create_registry_value(Value::Integer(n)).unwrap());
        for n in 0..CACHE_PER_HOOK as u64 + 10 {
            registry.store(key(call, n), slot(&lua, n as i64));
        }
        assert_eq!(registry.cached(&key(call, 0)), None, "the coldest went");
        assert_eq!(
            registry.cache_len_of("tool.call"),
            CACHE_PER_HOOK,
            "one entry per key, bounded"
        );
        // A read is a use: a row scanned again keeps its place against churn
        // that evicts a row nobody re-read.
        registry.cached(&key(call, 11)).unwrap();
        for n in 10_000..10_060u64 {
            registry.store(key(call, n), slot(&lua, n as i64));
        }
        assert!(
            registry.cached(&key(call, 11)).is_some(),
            "the read entry survived the churn"
        );
        assert_eq!(
            registry.cached(&key(call, 10)),
            None,
            "the unread entry went first"
        );
        registry.store(key(call, 20), slot(&lua, 999));
        assert_eq!(
            lua.registry_value::<Value>(&registry.cached(&key(call, 20)).unwrap())
                .unwrap(),
            Value::Integer(999),
            "the same key replaced its own entry"
        );
        assert_eq!(
            registry.cache_len_of("tool.call"),
            CACHE_PER_HOOK,
            "one entry per key, bounded"
        );
        // One hook's churn never touches another's cache.
        registry.store(key(other, 1), slot(&lua, 42));
        for n in 20_000..CACHE_PER_HOOK as u64 + 20_010 {
            registry.store(key(call, n), slot(&lua, n as i64));
        }
        assert_eq!(
            lua.registry_value::<Value>(&registry.cached(&key(other, 1)).unwrap())
                .unwrap(),
            Value::Integer(42),
            "another hook's entry survived the churn"
        );
        assert_eq!(registry.cache_len(), CACHE_PER_HOOK + 1);
    }

    #[test]
    fn a_vm_that_cannot_stand_for_a_key_hashes_to_none() {
        let lua = Lua::new();
        // A plain table hashes by content.
        let plain = lua
            .load("return { text = 'hi', rows = { 1, 2 } }")
            .eval::<Value>()
            .unwrap();
        let plain_hash = vm_hash(&plain).expect("a plain vm hashes");
        let same = lua
            .load("return { rows = { 1, 2 }, text = 'hi' }")
            .eval::<Value>()
            .unwrap();
        assert_eq!(
            vm_hash(&same),
            Some(plain_hash),
            "field order does not move the hash"
        );
        // A proxy (a metatable between the caller and the data) never caches.
        let proxy = lua
            .load("return setmetatable({}, { __index = { text = 'hi' } })")
            .eval::<Value>()
            .unwrap();
        assert_eq!(vm_hash(&proxy), None, "a metatable is uncacheable");
        // A cycle reaches the depth bound, not an error.
        let cyclic = lua
            .load("local t = {} t.self = t return t")
            .eval::<Value>()
            .unwrap();
        assert_eq!(vm_hash(&cyclic), None, "a cycle is uncacheable");
        // An `id` with a `_rev` stands for the whole vm, however big it is:
        // the revision says when it moved, the id which vm moved.
        let rev = lua
            .load("return { id = 'm', _rev = 7, payload = string.rep('x', 1000) }")
            .eval::<Value>()
            .unwrap();
        let rev_hash = vm_hash(&rev).expect("a rev vm hashes");
        let rev_moved = lua
            .load("return { id = 'm', _rev = 8 }")
            .eval::<Value>()
            .unwrap();
        assert_ne!(vm_hash(&rev_moved), Some(rev_hash), "a moved rev moves");
        let rev_same = lua
            .load("return { id = 'm', _rev = 7 }")
            .eval::<Value>()
            .unwrap();
        assert_eq!(
            vm_hash(&rev_same),
            Some(rev_hash),
            "the id and rev alone are the vm"
        );
        let other_vm = lua
            .load("return { id = 'other', _rev = 7 }")
            .eval::<Value>()
            .unwrap();
        assert_ne!(
            vm_hash(&other_vm),
            Some(rev_hash),
            "a revision is unique per vm id: another vm at revision 7 is another draw"
        );
        // A `_rev` with no `id` stands for nothing: the full walk runs, so
        // two different vms at the same revision are two draws.
        let bare_a = lua
            .load("return { _rev = 7, payload = 'a' }")
            .eval::<Value>()
            .unwrap();
        let bare_b = lua
            .load("return { _rev = 7, payload = 'b' }")
            .eval::<Value>()
            .unwrap();
        assert_ne!(
            vm_hash(&bare_a),
            vm_hash(&bare_b),
            "a rev without an id is an ordinary field"
        );
    }

    #[test]
    fn an_unknown_hook_gets_the_nearest_name_and_a_distance_gate() {
        assert_eq!(edit_distance("demo.card", "demo.card"), 0);
        let known = ["demo.card".to_string(), "demo.row".to_string()];
        assert_eq!(nearest_name("demo.crd", &known), Some("demo.card"));
        assert_eq!(nearest_name("tool.call", &known), None);
        let message = unknown_hook_message("demo.crd", &known);
        assert!(
            message.contains("unknown hook \"demo.crd\" (did you mean \"demo.card\"?)"),
            "{message}"
        );
    }

    fn entry(owner: ClaimOwner, seq: u64) -> HookEntry {
        HookEntry {
            name: "demo.card".into(),
            key: "*".into(),
            owner,
            callback: format!("c{seq}"),
            version: 1,
            class: HookClass::Card,
            seq,
            stats: CallStats::default(),
        }
    }

    fn call(us: u64, budget_us: u64, error: Option<&str>) -> FinishedCall<'_> {
        FinishedCall {
            us,
            budget_us,
            error,
        }
    }

    #[test]
    fn hooks_of_one_owner_replace_and_owners_stack_by_rank() {
        let mut registry = SurfaceRegistry::default();
        let lua = Lua::new();
        let mut callbacks = CallbackTable::new();
        let park = |lua: &Lua, callbacks: &mut CallbackTable, id: &str| {
            let function = lua.create_function(|_, ()| Ok(Value::Nil)).unwrap();
            callbacks.insert(id, lua.create_registry_value(function).unwrap());
        };
        park(&lua, &mut callbacks, "c2");
        park(&lua, &mut callbacks, "c3");
        park(&lua, &mut callbacks, "c4");
        let plugin = ClaimOwner::Plugin {
            name: "foo".into(),
            root: crate::claims::PluginRootKind::User,
        };
        registry.set_hook(entry(plugin.clone(), 1));
        registry.set_hook(entry(plugin.clone(), 2));
        assert_eq!(registry.hook_rows().len(), 1, "a re-set replaces");
        registry.set_hook(entry(ClaimOwner::User, 3));
        registry.set_hook(entry(ClaimOwner::Host, 4));
        // The chain runs the highest rank first: user, plugin, host.
        let order: Vec<String> = registry.hook_rows().into_iter().map(|r| r.owner).collect();
        assert_eq!(order, ["user", "plugin:foo", "host"]);
        let chain = registry.chain("demo.card", "*", &lua, &callbacks);
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[0].owner, ClaimOwner::User);
        assert_eq!(chain[2].owner, ClaimOwner::Host);
    }

    #[test]
    fn the_chain_skips_disabled_hooks_and_resolves_its_functions() {
        let mut registry = SurfaceRegistry::default();
        let mut broken = entry(ClaimOwner::Host, 1);
        for error in ["one", "two", "three"] {
            broken.stats.failure.record_failure(error.into());
        }
        assert!(broken.stats.failure.disabled_for_this_build);
        registry.set_hook(broken);
        registry.set_hook(entry(ClaimOwner::User, 2));
        let mut keyed = entry(ClaimOwner::User, 3);
        keyed.key = "shell".into();
        keyed.callback = "wc".into();
        registry.set_hook(keyed);
        let lua = Lua::new();
        let mut callbacks = CallbackTable::new();
        let function = lua.create_function(|_, ()| Ok(Value::Nil)).unwrap();
        callbacks.insert("wc", lua.create_registry_value(function).unwrap());
        // Only the parked function runs: the disabled hook and the ones
        // whose callback is gone (c2, never parked) are left out.
        assert_eq!(registry.chain("demo.card", "*", &lua, &callbacks).len(), 0);
        let chain = registry.chain("demo.card", "shell", &lua, &callbacks);
        assert_eq!(chain.len(), 1, "the specific hook, its function parked");
        assert!(!chain[0].wildcard, "the specific hook is not the wildcard");
    }

    #[test]
    fn del_takes_only_the_callers_hooks_and_only_the_key_named() {
        let mut registry = SurfaceRegistry::default();
        let plugin = ClaimOwner::Plugin {
            name: "foo".into(),
            root: crate::claims::PluginRootKind::User,
        };
        registry.set_hook(entry(plugin.clone(), 1));
        let mut keyed = entry(plugin.clone(), 2);
        keyed.key = "shell".into();
        registry.set_hook(keyed);
        registry.set_hook(entry(ClaimOwner::User, 3));
        assert_eq!(registry.del_hooks(&plugin, "demo.card", Some("*")), ["c1"]);
        assert_eq!(registry.hook_rows().len(), 2);
        assert_eq!(registry.del_hooks(&plugin, "demo.card", None), ["c2"]);
        assert_eq!(registry.hook_rows().len(), 1);
        assert!(registry.del_hooks(&plugin, "demo.card", None).is_empty());
    }

    #[test]
    fn a_bad_key_or_a_stale_version_is_a_load_error() {
        let lua = Lua::new();
        let mut registry = SurfaceRegistry::default();
        let defaults = Arc::new(
            lua.create_registry_value(lua.create_table().unwrap())
                .unwrap(),
        );
        registry.define(SurfaceSpec {
            id: "demo".into(),
            version: 2,
            groups: vec!["part".into()],
            defaults,
            hooks: BTreeMap::from([
                (
                    "card".to_string(),
                    HookDecl {
                        class: HookClass::Card,
                        keys: Some(vec!["shell".into(), "grep".into()]),
                        cache: true,
                    },
                ),
                (
                    "row".to_string(),
                    HookDecl {
                        class: HookClass::Row,
                        keys: None,
                        cache: true,
                    },
                ),
            ]),
            replace: false,
            owner: ClaimOwner::Host,
            source: "test".into(),
        });
        let ok = registry
            .validate_hook("demo.card", Some("shell"), None)
            .unwrap();
        assert_eq!(ok.class, HookClass::Card);
        assert_eq!(ok.version, 2);
        assert!(
            registry.validate_hook("demo.card", None, None).is_ok(),
            "no key means the wildcard"
        );
        for (name, key, version, words) in [
            (
                "demo.card",
                Some("cat"),
                None,
                &["bad key \"cat\"", "declared the keys shell, grep"][..],
            ),
            (
                "demo.card",
                None,
                Some(1),
                &["declares version 1", "at version 2"],
            ),
            ("demo.card", Some("a b"), None, &["bad key \"a b\""]),
            ("tool.call", None, None, &["unknown hook \"tool.call\""]),
        ] {
            let error = registry
                .validate_hook(name, key, version)
                .err()
                .unwrap_or_else(|| panic!("{name} passed"));
            for word in words {
                assert!(error.contains(word), "{name}: {error}");
            }
        }
    }

    #[test]
    fn three_over_budget_calls_in_the_window_warn_once() {
        let mut registry = SurfaceRegistry::default();
        let owner = ClaimOwner::User;
        registry.set_hook(entry(owner.clone(), 1));
        let start = Instant::now();
        let mut notices = Vec::new();
        for n in 0..6 {
            notices.extend(registry.record_call(
                "demo.card",
                "*",
                &owner,
                call(2_000, 1_000, None),
                start + Duration::from_millis(n * 500),
            ));
        }
        assert_eq!(notices.len(), 1, "one warning per hook per session");
        assert_eq!(
            notices[0].message,
            "hook demo.card (user) took 2 ms, budget 1 ms"
        );
        // Calls outside the window do not add up, and the session keeps its
        // one warning anyway.
        let later = start + Duration::from_secs(30);
        for n in 0..3 {
            notices.extend(registry.record_call(
                "demo.card",
                "*",
                &owner,
                call(2_000, 1_000, None),
                later + Duration::from_millis(n * 100),
            ));
        }
        assert_eq!(notices.len(), 1);
        assert_eq!(registry.hook_rows()[0].over_budget, 9);
        assert_eq!(registry.hook_rows()[0].max_us, 2_000);
    }

    #[test]
    fn three_errors_in_a_row_disable_and_each_distinct_error_is_reported_once() {
        let mut registry = SurfaceRegistry::default();
        let owner = ClaimOwner::Plugin {
            name: "foo".into(),
            root: crate::claims::PluginRootKind::Bundled,
        };
        registry.set_hook(entry(owner.clone(), 1));
        let now = Instant::now();
        let mut messages = Vec::new();
        for _ in 0..2 {
            messages.extend(registry.record_call(
                "demo.card",
                "*",
                &owner,
                call(10, 1_000, Some("boom")),
                now,
            ));
        }
        assert_eq!(messages.len(), 1, "the same error twice is one report");
        assert_eq!(
            messages[0].message,
            "E: hook demo.card (plugin:foo): boom. Built-in shown."
        );
        assert!(!registry.hook_rows()[0].disabled);
        messages.extend(registry.record_call(
            "demo.card",
            "*",
            &owner,
            call(10, 1_000, Some("boom again")),
            now,
        ));
        assert_eq!(messages.len(), 2, "a distinct error is its own report");
        assert!(registry.hook_rows()[0].disabled, "three in a row disable");
        messages.extend(registry.record_call(
            "demo.card",
            "*",
            &owner,
            call(10, 1_000, Some("boom again")),
            now,
        ));
        assert_eq!(messages.len(), 2, "a disabled hook is not called again");
    }

    #[test]
    fn a_success_between_errors_resets_the_count() {
        let mut registry = SurfaceRegistry::default();
        let owner = ClaimOwner::User;
        registry.set_hook(entry(owner.clone(), 1));
        let now = Instant::now();
        for error in [Some("one"), None, Some("two"), None, Some("three")] {
            registry.record_call("demo.card", "*", &owner, call(10, 1_000, error), now);
        }
        assert!(
            !registry.hook_rows()[0].disabled,
            "no three errors in a row"
        );
        assert_eq!(
            registry.hook_rows()[0].last_error,
            "three",
            "the last error stays named"
        );
    }
}
