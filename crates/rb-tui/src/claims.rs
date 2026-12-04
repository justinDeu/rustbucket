//! Who holds a UI registry slot, and who wins when two claim it.
//!
//! A registration never raises on a conflict. Every claimant is kept with the
//! owner the loader knew while the claiming file ran, and the claimant of the
//! highest rank holds the slot (plugins 6.5, decision 6 of the overhaul plan).

use std::collections::BTreeMap;

/// Where a plugin was found. Ascending rank: a plugin the session was opened
/// with beats a project's, which beats the user's, which beats the bundled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PluginRootKind {
    Bundled,
    User,
    Project,
    Session,
}

impl PluginRootKind {
    pub fn word(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::User => "user",
            Self::Project => "project",
            Self::Session => "session",
        }
    }
}

/// The root kind of each plugin the UI loader runs, by plugin name, and
/// whether the file running now is the project's local one, which ranks above
/// the shared project file (`Owner::Project` names both).
#[derive(Clone, Debug, Default)]
pub struct PluginRoots {
    kinds: BTreeMap<String, PluginRootKind>,
    project_local: bool,
}

impl PluginRoots {
    pub fn insert(&mut self, name: String, kind: PluginRootKind) {
        self.kinds.insert(name, kind);
    }

    pub fn get(&self, name: &str) -> Option<&PluginRootKind> {
        self.kinds.get(name)
    }

    pub fn is_project_local(&self) -> bool {
        self.project_local
    }

    /// Say whether the project's local file is the one running.
    pub fn set_project_local(&mut self, local: bool) {
        self.project_local = local;
    }
}

/// Who made a claim. The user's files and a project's files rank above every
/// plugin, and a project's local file above its shared one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ClaimOwner {
    /// Rust, and Lua the host runs as itself.
    Host,
    Plugin {
        name: String,
        root: PluginRootKind,
    },
    User,
    Project,
    ProjectLocal,
}

impl ClaimOwner {
    /// Higher wins. Equal ranks fall back to load order.
    pub fn rank(&self) -> u8 {
        match self {
            Self::Host => 0,
            Self::Plugin { root, .. } => *root as u8,
            Self::User => 4,
            Self::Project => 5,
            Self::ProjectLocal => 6,
        }
    }

    /// The owner as `Owner::key` words it: `user`, `project`, `host` or
    /// `plugin:<name>`.
    pub fn key(&self) -> String {
        match self {
            Self::Host => "host".to_string(),
            Self::Plugin { name, .. } => format!("plugin:{name}"),
            Self::User => "user".to_string(),
            Self::Project => "project".to_string(),
            Self::ProjectLocal => "project-local".to_string(),
        }
    }

    pub fn plugin_name(&self) -> Option<&str> {
        match self {
            Self::Plugin { name, .. } => Some(name),
            _ => None,
        }
    }

    /// A default the program ships: overriding it is the point of a config,
    /// so it is listed but not warned about.
    pub fn is_bundled(&self) -> bool {
        matches!(
            self,
            Self::Host
                | Self::Plugin {
                    root: PluginRootKind::Bundled,
                    ..
                }
        )
    }

    /// The owner of the running call, from the attribution the loader keeps
    /// (`rb_lua::attribution`) and the root kinds of the plugins it runs. A
    /// plugin the loader never announced counts as bundled.
    pub fn of_call(lua: &mlua::Lua, roots: &std::sync::Mutex<PluginRoots>) -> Self {
        let owner = rb_lua::attribution::effective(lua).owner;
        Self::from_owner(&owner, &roots.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn from_owner(owner: &rb_lua::Owner, roots: &PluginRoots) -> Self {
        match owner {
            rb_lua::Owner::Host => Self::Host,
            rb_lua::Owner::User => Self::User,
            rb_lua::Owner::Project if roots.project_local => Self::ProjectLocal,
            rb_lua::Owner::Project => Self::Project,
            rb_lua::Owner::Plugin(name) => Self::Plugin {
                root: roots.get(name).copied().unwrap_or(PluginRootKind::Bundled),
                name: name.clone(),
            },
        }
    }

    /// The claimant that holds a slot among `claims`: the highest rank, and
    /// among equals the one that claimed first.
    pub fn winner<T>(claims: impl IntoIterator<Item = (T, u8, u64)>) -> Option<T> {
        claims
            .into_iter()
            .max_by_key(|(_, rank, seq)| (*rank, std::cmp::Reverse(*seq)))
            .map(|(item, _, _)| item)
    }
}

/// A claim another claim took the slot from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shadowed {
    /// What the registry holds the claim under: `insert <C-b>`, `command
    /// /wordcount`.
    pub slot: String,
    pub loser: ClaimOwner,
    pub loser_what: String,
    pub winner: ClaimOwner,
    pub winner_what: String,
}

impl Shadowed {
    /// Whether to warn. A bundled default that a stronger claimant took is
    /// the config doing its job. Everything else is somebody's feature that
    /// lost a slot.
    pub fn is_worth_a_warning(&self) -> bool {
        !(self.loser.is_bundled() && self.winner.rank() > self.loser.rank())
    }

    /// `insert <C-b>: plugin:wordcount's toggle_panel.wordcount is shadowed by
    /// user's mouse.toggle`.
    pub fn message(&self) -> String {
        format!(
            "{}: {}'s {} is shadowed by {}'s {}",
            self.slot,
            self.loser.key(),
            self.loser_what,
            self.winner.key(),
            self.winner_what,
        )
    }
}

/// Who holds each named slot of the registries other than the keymap:
/// commands, actions, panels, themes, statusline segments and compositions,
/// completion sources. The registry keeps the spec of the holder only, so a
/// claim asks here first and installs its spec when it holds the slot.
#[derive(Debug, Default)]
pub struct SlotClaims {
    slots: BTreeMap<(&'static str, String), Slot>,
    next_seq: u64,
}

#[derive(Debug, Clone)]
struct Slot {
    holder: Held,
    losers: Vec<Held>,
}

/// What [`SlotClaims::checkpoint`] saved.
pub struct Checkpoint(Option<Slot>);

#[derive(Debug, Clone)]
struct Held {
    owner: ClaimOwner,
    what: String,
    seq: u64,
}

impl SlotClaims {
    /// Claim slot `id` of registry `kind` for `owner`. Returns whether the
    /// caller should install its spec: the slot was free, `owner` already
    /// held it, or `owner` outranks the holder. An equal rank does not take
    /// a slot from the claimant that came first, except for `force`, an
    /// explicit replace, which wins ties too. No claim takes a slot from a
    /// higher rank.
    pub fn claim(
        &mut self,
        kind: &'static str,
        id: &str,
        owner: ClaimOwner,
        what: impl Into<String>,
        force: bool,
    ) -> bool {
        let claim = Held {
            owner,
            what: what.into(),
            seq: self.next_seq,
        };
        self.next_seq += 1;
        let Some(slot) = self.slots.get_mut(&(kind, id.to_string())) else {
            self.slots.insert(
                (kind, id.to_string()),
                Slot {
                    holder: claim,
                    losers: Vec::new(),
                },
            );
            return true;
        };
        if slot.holder.owner == claim.owner {
            // A claim made again is a new claim: a `clear` called between
            // the two removes the first and not this one.
            slot.holder.what = claim.what;
            slot.holder.seq = claim.seq;
            return true;
        }
        slot.losers.retain(|l| l.owner != claim.owner);
        let (mine, held) = (claim.owner.rank(), slot.holder.owner.rank());
        let takes = mine > held || (force && mine == held);
        if takes {
            let displaced = std::mem::replace(&mut slot.holder, claim);
            slot.losers.push(displaced);
        } else {
            slot.losers.push(claim);
        }
        takes
    }

    /// The state of a slot, to put back when the registration that claimed it
    /// fails afterwards.
    pub fn checkpoint(&self, kind: &'static str, id: &str) -> Checkpoint {
        Checkpoint(self.slots.get(&(kind, id.to_string())).cloned())
    }

    pub fn rollback(&mut self, kind: &'static str, id: &str, checkpoint: Checkpoint) {
        match checkpoint.0 {
            Some(slot) => self.slots.insert((kind, id.to_string()), slot),
            None => self.slots.remove(&(kind, id.to_string())),
        };
    }

    /// The slot is gone from its registry (`clear`, `remove`).
    pub fn release(&mut self, kind: &'static str, id: &str) {
        self.slots.remove(&(kind, id.to_string()));
    }

    /// Every slot of `kind` is gone from its registry.
    pub fn release_kind(&mut self, kind: &'static str) {
        self.slots.retain(|(k, _), _| *k != kind);
    }

    /// The sequence number the next claim gets: a call that waits to be
    /// applied remembers it, to tell the claims made before it from the ones
    /// after.
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Whether the holder of a slot is below a caller of `rank` that called
    /// at `seq`: of a lower rank, or of the same rank and claimed before.
    pub fn holder_is_below(&self, kind: &'static str, id: &str, rank: u8, seq: u64) -> bool {
        self.slots.get(&(kind, id.to_string())).is_some_and(|slot| {
            let held = &slot.holder;
            held.owner.rank() < rank || (held.owner.rank() == rank && held.seq < seq)
        })
    }

    /// The ids of `kind` whose holder is below the caller, as
    /// [`holder_is_below`](Self::holder_is_below) says.
    pub fn ids_below(&self, kind: &'static str, rank: u8, seq: u64) -> Vec<String> {
        self.slots
            .keys()
            .filter(|(k, _)| *k == kind)
            .filter(|(k, id)| self.holder_is_below(k, id, rank, seq))
            .map(|(_, id)| id.clone())
            .collect()
    }

    /// The holder of a slot.
    pub fn holder(&self, kind: &'static str, id: &str) -> Option<&ClaimOwner> {
        self.slots
            .get(&(kind, id.to_string()))
            .map(|slot| &slot.holder.owner)
    }

    /// One finding per claimant that lost a slot and is worth hearing about.
    pub fn shadowed(&self) -> Vec<Shadowed> {
        let mut out = Vec::new();
        for ((kind, id), slot) in &self.slots {
            let mut losers: Vec<&Held> = slot.losers.iter().collect();
            losers.sort_by_key(|l| (std::cmp::Reverse(l.owner.rank()), l.seq));
            for loser in losers {
                let found = Shadowed {
                    slot: format!("{kind} {id}"),
                    loser: loser.owner.clone(),
                    loser_what: loser.what.clone(),
                    winner: slot.holder.owner.clone(),
                    winner_what: slot.holder.what.clone(),
                };
                // Plugins amend each other's layouts with `replace`: that is
                // what it is for. Only a layout the user or a project took
                // from a plugin is of note.
                let plugins_only = *kind == "layout"
                    && loser.owner.plugin_name().is_some()
                    && slot.holder.owner.plugin_name().is_some();
                if found.is_worth_a_warning() && !plugins_only {
                    out.push(found);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str, root: PluginRootKind) -> ClaimOwner {
        ClaimOwner::Plugin {
            name: name.to_string(),
            root,
        }
    }

    #[test]
    fn rank_follows_decision_six() {
        let order = [
            plugin("a", PluginRootKind::Bundled),
            plugin("a", PluginRootKind::User),
            plugin("a", PluginRootKind::Project),
            plugin("a", PluginRootKind::Session),
            ClaimOwner::User,
            ClaimOwner::Project,
        ];
        for pair in order.windows(2) {
            assert!(pair[0].rank() < pair[1].rank(), "{pair:?}");
        }
        assert_eq!(
            ClaimOwner::Host.rank(),
            plugin("a", PluginRootKind::Bundled).rank()
        );
    }

    #[test]
    fn winner_is_highest_rank_then_first_in_load_order() {
        assert_eq!(
            ClaimOwner::winner([("late", 1, 9), ("early", 1, 2), ("low", 0, 0)]),
            Some("early")
        );
        assert_eq!(
            ClaimOwner::winner([("plugin", 3, 0), ("user", 4, 7)]),
            Some("user")
        );
        assert_eq!(
            ClaimOwner::winner(std::iter::empty::<(u8, u8, u64)>()),
            None
        );
    }

    #[test]
    fn overriding_a_bundled_default_is_not_worth_a_warning() {
        let shadow = |loser: ClaimOwner, winner: ClaimOwner| Shadowed {
            slot: "insert <C-b>".into(),
            loser,
            loser_what: "a".into(),
            winner,
            winner_what: "b".into(),
        };
        let bundled = plugin("ui", PluginRootKind::Bundled);
        assert!(!shadow(bundled.clone(), ClaimOwner::User).is_worth_a_warning());
        assert!(shadow(bundled.clone(), bundled.clone()).is_worth_a_warning());
        assert!(shadow(plugin("w", PluginRootKind::User), ClaimOwner::User).is_worth_a_warning());
    }

    #[test]
    fn message_names_both_owners() {
        let shadow = Shadowed {
            slot: "insert <C-b>".into(),
            loser: plugin("wordcount", PluginRootKind::User),
            loser_what: "toggle_panel.wordcount".into(),
            winner: ClaimOwner::User,
            winner_what: "mouse.toggle".into(),
        };
        assert_eq!(
            shadow.message(),
            "insert <C-b>: plugin:wordcount's toggle_panel.wordcount is shadowed by user's mouse.toggle"
        );
    }

    #[test]
    fn a_taken_slot_goes_to_the_higher_rank_and_to_the_first_of_equals() {
        let mut claims = SlotClaims::default();
        let a = plugin("a", PluginRootKind::User);
        let b = plugin("b", PluginRootKind::User);
        assert!(claims.claim("command", "x", a.clone(), "a's", false));
        assert!(
            !claims.claim("command", "x", b.clone(), "b's", false),
            "equal rank: first wins"
        );
        assert!(claims.claim("command", "x", ClaimOwner::User, "mine", false));
        assert_eq!(claims.holder("command", "x"), Some(&ClaimOwner::User));
        let found = claims.shadowed();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|f| f.winner == ClaimOwner::User));
    }

    #[test]
    fn force_wins_ties_and_never_a_higher_rank() {
        let mut claims = SlotClaims::default();
        assert!(claims.claim("panel", "p", ClaimOwner::User, "u", false));
        let bundled = plugin("a", PluginRootKind::Bundled);
        assert!(!claims.claim("panel", "p", bundled, "a", true));
        assert_eq!(claims.holder("panel", "p"), Some(&ClaimOwner::User));
        let mut claims = SlotClaims::default();
        let (a, b) = (
            plugin("a", PluginRootKind::User),
            plugin("b", PluginRootKind::User),
        );
        assert!(claims.claim("panel", "p", a, "a", false));
        assert!(!claims.claim("panel", "p", b.clone(), "b", false));
        assert!(claims.claim("panel", "p", b, "b", true));
        assert_eq!(
            claims.holder("panel", "p").map(ClaimOwner::key),
            Some("plugin:b".into())
        );
    }

    #[test]
    fn a_rollback_restores_the_holder() {
        let mut claims = SlotClaims::default();
        claims.claim("c", "x", plugin("a", PluginRootKind::User), "a", false);
        let cp = claims.checkpoint("c", "x");
        claims.claim("c", "x", ClaimOwner::User, "u", false);
        claims.rollback("c", "x", cp);
        assert_eq!(
            claims.holder("c", "x").map(ClaimOwner::key),
            Some("plugin:a".into())
        );
        let cp = claims.checkpoint("c", "y");
        claims.claim("c", "y", ClaimOwner::User, "u", false);
        claims.rollback("c", "y", cp);
        assert_eq!(claims.holder("c", "y"), None);
    }

    #[test]
    fn the_projects_local_file_outranks_its_shared_file_and_the_user() {
        assert!(ClaimOwner::ProjectLocal.rank() > ClaimOwner::Project.rank());
        assert!(ClaimOwner::Project.rank() > ClaimOwner::User.rank());
        let mut claims = SlotClaims::default();
        assert!(claims.claim("panel", "p", ClaimOwner::Project, "shared", false));
        assert!(claims.claim("panel", "p", ClaimOwner::ProjectLocal, "local", false));
        assert!(!claims.claim("panel", "p", ClaimOwner::Project, "shared again", false));
        assert_eq!(claims.holder("panel", "p"), Some(&ClaimOwner::ProjectLocal));
        assert_eq!(ClaimOwner::ProjectLocal.key(), "project-local");
    }

    #[test]
    fn a_call_from_the_local_file_ranks_as_the_local_file() {
        let mut roots = PluginRoots::default();
        assert_eq!(
            ClaimOwner::from_owner(&rb_lua::Owner::Project, &roots),
            ClaimOwner::Project
        );
        roots.set_project_local(true);
        assert_eq!(
            ClaimOwner::from_owner(&rb_lua::Owner::Project, &roots),
            ClaimOwner::ProjectLocal
        );
        assert_eq!(
            ClaimOwner::from_owner(&rb_lua::Owner::User, &roots),
            ClaimOwner::User
        );
    }
}
