//! Who a call belongs to: the root and the caller (plugins 6.5).
//!
//! The host computes the owner of every `rb` call from two facts it
//! controls. The root is the entry script, user or project file, setup
//! function or registered callback the host started, and its owner. The host
//! records the root on every thread it creates, and a coroutine plugin code
//! creates inherits the root of the thread that created it. The caller is the
//! nearest Lua function on the stack below the binding. Its chunk name, which
//! the host chose, gives the owner of the environment the chunk was loaded in.

use crate::shared::Shared;
use mlua::Lua;

/// An owner of code and of the registrations it makes.
///
/// The order of the three non-plugin owners is the order of their authority
/// over one another: when a user file and a project file meet in one call,
/// the project's limits apply.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Owner {
    /// Rust, and Lua the host ships and runs as itself.
    Host,
    User,
    Project,
    Plugin(String),
}

impl Owner {
    pub fn plugin(&self) -> Option<&str> {
        match self {
            Owner::Plugin(name) => Some(name),
            _ => None,
        }
    }

    pub fn is_plugin(&self) -> bool {
        matches!(self, Owner::Plugin(_))
    }

    /// The owner as one word: `host`, `user`, `project` or `plugin:<name>`.
    pub fn key(&self) -> String {
        match self {
            Owner::Host => "host".to_string(),
            Owner::User => "user".to_string(),
            Owner::Project => "project".to_string(),
            Owner::Plugin(name) => format!("plugin:{name}"),
        }
    }

    pub fn from_key(key: &str) -> Owner {
        match key {
            "user" => Owner::User,
            "project" => Owner::Project,
            other => match other.strip_prefix("plugin:") {
                Some(name) => Owner::Plugin(name.to_string()),
                None => Owner::Host,
            },
        }
    }
}

/// What the host started: an owner and a label for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub owner: Owner,
    pub label: String,
}

impl Root {
    pub fn new(owner: Owner, label: impl Into<String>) -> Self {
        Self {
            owner,
            label: label.into(),
        }
    }

    pub fn host(label: impl Into<String>) -> Self {
        Self::new(Owner::Host, label)
    }
}

/// The owner a call is attributed to, and the second owner whose limits it
/// must also pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attribution {
    pub owner: Owner,
    /// Set when a plugin's code runs under another plugin's root: the call
    /// must pass both owners' capabilities and grants.
    pub also: Option<Owner>,
}

impl Attribution {
    /// Every owner whose capabilities and grants the call must pass.
    pub fn checked(&self) -> impl Iterator<Item = &Owner> {
        std::iter::once(&self.owner).chain(self.also.as_ref())
    }
}

/// The effective owner for a root and a caller (plugins 6.5):
///
/// | Root | Caller | Effective owner |
/// |---|---|---|
/// | user | user | user |
/// | project | project | project |
/// | user and project, either order | | project |
/// | a plugin P | not a plugin | P |
/// | not a plugin | a plugin P | P |
/// | plugin P | plugin Q, Q not P | Q, and P also checked |
pub fn attribute(root: &Owner, caller: &Owner) -> Attribution {
    match (root, caller) {
        (Owner::Plugin(p), Owner::Plugin(q)) if p == q => Attribution {
            owner: root.clone(),
            also: None,
        },
        (Owner::Plugin(_), Owner::Plugin(_)) => Attribution {
            owner: caller.clone(),
            also: Some(root.clone()),
        },
        (Owner::Plugin(_), _) => Attribution {
            owner: root.clone(),
            also: None,
        },
        (_, Owner::Plugin(_)) => Attribution {
            owner: caller.clone(),
            also: None,
        },
        (a, b) => Attribution {
            owner: a.max(b).clone(),
            also: None,
        },
    }
}

/// Chunk names. The host chooses every one of them, and the owner of a chunk
/// is read back from its name. A script cannot name a chunk: `load` in a
/// plugin environment forces the prefix (`env`).
pub mod chunk {
    use super::Owner;

    pub fn bundled(plugin: &str, path: &str) -> String {
        format!("bundled:{plugin}/{path}")
    }

    pub fn installed(plugin: &str, rev: &str, path: &str) -> String {
        format!("installed:{plugin}@{rev}/{path}")
    }

    pub fn session(plugin: &str, path: &str) -> String {
        format!("session:{plugin}/{path}")
    }

    pub fn user(path: &str) -> String {
        format!("user:{path}")
    }

    pub fn project(path: &str) -> String {
        format!("project:{path}")
    }

    /// The name of a chunk a script made with `load`: the owner's prefix
    /// (the part of a chunk name before the path, without a trailing slash)
    /// and the name the script gave.
    pub fn loaded(prefix: &str, name: &str) -> String {
        format!("{}/load:{name}", prefix.trim_end_matches('/'))
    }

    /// The owner of the environment a chunk was loaded in. A name the host
    /// did not build from one of the schemes above belongs to the host.
    pub fn owner_of(name: &str) -> Owner {
        // A file chunk keeps Lua's `@` in front of its name.
        let name = name.strip_prefix('@').unwrap_or(name);
        let Some((scheme, rest)) = name.split_once(':') else {
            return Owner::Host;
        };
        match scheme {
            "user" => Owner::User,
            "project" => Owner::Project,
            "bundled" | "session" => plugin_named(rest, &['/']),
            "installed" => plugin_named(rest, &['@', '/']),
            _ => Owner::Host,
        }
    }

    fn plugin_named(rest: &str, ends: &[char]) -> Owner {
        let end = rest.find(ends).unwrap_or(rest.len());
        match &rest[..end] {
            "" => Owner::Host,
            name => Owner::Plugin(name.to_string()),
        }
    }
}

/// The chunk of the environment bootstrap. Frames of its wrappers are not
/// callers.
pub(crate) const BOOTSTRAP_CHUNK: &str = "rb-lua:env";

/// Run `f` with `root` as the root of every call it makes. The root ends when
/// `f` returns or unwinds.
///
/// The guard cuts the root stack back to its depth on entry, not by one pop:
/// a deadline can end a thread's run inside the wrappers of `coroutine`
/// before they pop the root they pushed, and an entry left behind would
/// attribute every later call to that thread's owner.
pub fn with_root<R>(lua: &Lua, root: Root, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<(std::sync::Arc<Shared>, usize)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some((shared, depth)) = &self.0 {
                shared.truncate_roots(*depth);
            }
        }
    }
    let entered = Shared::of(lua).ok().map(|shared| {
        let depth = shared.push_root(root);
        (shared, depth)
    });
    let _restore = Restore(entered);
    f()
}

/// The root the host started most recently and has not finished.
pub fn current_root(lua: &Lua) -> Root {
    Shared::of(lua)
        .ok()
        .and_then(|shared| shared.current_root())
        .unwrap_or_else(|| Root::host("host"))
}

/// The owner of the nearest Lua function below the running binding.
pub fn caller_owner(lua: &Lua) -> Owner {
    // Level 0 is the binding. Frames of C functions (`pcall`) and of the
    // bootstrap's wrappers are not callers: the first frame of a chunk the
    // host named is.
    for level in 1..64 {
        let found = lua.inspect_stack(level, |debug| {
            let source = debug.source();
            match (source.what, source.source) {
                ("C", _) => None,
                (_, Some(name)) if name == BOOTSTRAP_CHUNK => None,
                (_, name) => Some(chunk::owner_of(name.as_deref().unwrap_or(""))),
            }
        });
        match found {
            None => return Owner::Host,
            Some(Some(owner)) => return owner,
            Some(None) => {}
        }
    }
    Owner::Host
}

/// The chunk of the nearest Lua function below the running binding: the
/// file a call came from, `@` and all stripped, for a message that names
/// it.
pub fn caller_chunk(lua: &Lua) -> Option<String> {
    for level in 1..64 {
        let found = lua.inspect_stack(level, |debug| {
            let source = debug.source();
            match (source.what, source.source) {
                ("C", _) => None,
                (_, Some(name)) if name == BOOTSTRAP_CHUNK => None,
                (_, name) => Some(name.map(|n| n.trim_start_matches('@').to_string())),
            }
        });
        match found {
            None => return None,
            Some(Some(chunk)) => return chunk,
            Some(None) => {}
        }
    }
    None
}

/// `file:line` of the nearest Lua function below the running binding, for a
/// message that points at the call.
pub fn caller_location(lua: &Lua) -> Option<String> {
    for level in 1..64 {
        let found = lua.inspect_stack(level, |debug| {
            let source = debug.source();
            match (source.what, source.source) {
                ("C", _) => None,
                (_, Some(name)) if name == BOOTSTRAP_CHUNK => None,
                (_, name) => {
                    let file = name.map(|n| n.trim_start_matches('@').to_string());
                    Some(file.map(|file| format!("{file}:{}", debug.current_line().unwrap_or(0))))
                }
            }
        });
        match found {
            None => return None,
            Some(Some(at)) => return at,
            Some(None) => {}
        }
    }
    None
}

/// `source` as Lua the host runs as itself: attribution looks past its
/// frames to whoever called into it, as it does for the bootstrap.
pub fn host_chunk<'a>(lua: &'a Lua, source: &'a str) -> mlua::chunk::Chunk<'a> {
    lua.load(source).set_name(BOOTSTRAP_CHUNK)
}

/// The effective owner of the running binding's call.
pub fn effective(lua: &Lua) -> Attribution {
    attribute(&current_root(lua).owner, &caller_owner(lua))
}

/// [`effective`] for a registration: a user or project registration is
/// accepted only while the loader runs the user's or the project's files
/// (plugins 2.4). A captured user function that registers later is rejected.
/// `what` names the call in the error, such as `rb.on`.
pub fn check_registration(lua: &Lua, what: &str) -> mlua::Result<Attribution> {
    let attribution = effective(lua);
    let shared = Shared::of(lua)?;
    if matches!(attribution.owner, Owner::User | Owner::Project)
        && !shared.registration_open(&attribution.owner)
    {
        let who = match attribution.owner {
            Owner::Project => "project",
            _ => "user",
        };
        return Err(mlua::Error::RuntimeError(format!(
            "{what}: a {who} registration is accepted only while the {who}'s files load"
        )));
    }
    Ok(attribution)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str) -> Owner {
        Owner::Plugin(name.to_string())
    }

    #[test]
    fn the_table_of_plugins_6_5_holds() {
        use Owner::*;
        let owner = |root: &Owner, caller: &Owner| attribute(root, caller).owner;
        assert_eq!(owner(&User, &User), User);
        assert_eq!(owner(&Project, &Project), Project);
        assert_eq!(owner(&User, &Project), Project);
        assert_eq!(owner(&Project, &User), Project);
        assert_eq!(owner(&plugin("p"), &User), plugin("p"));
        assert_eq!(owner(&plugin("p"), &Host), plugin("p"));
        assert_eq!(owner(&User, &plugin("p")), plugin("p"));
        assert_eq!(owner(&Host, &plugin("p")), plugin("p"));
        assert_eq!(owner(&Host, &User), User);
        let both = attribute(&plugin("p"), &plugin("q"));
        assert_eq!(both.owner, plugin("q"));
        assert_eq!(both.also, Some(plugin("p")));
        assert_eq!(both.checked().count(), 2);
        assert_eq!(attribute(&plugin("p"), &plugin("p")).checked().count(), 1);
    }

    #[test]
    fn a_chunk_name_gives_its_owner() {
        assert_eq!(
            chunk::owner_of(&chunk::bundled("git", "plugin/a.lua")),
            plugin("git")
        );
        assert_eq!(
            chunk::owner_of(&chunk::installed("git", "ab12", "lua/x.lua")),
            plugin("git")
        );
        assert_eq!(
            chunk::owner_of(&chunk::session("dev", "ui/a.lua")),
            plugin("dev")
        );
        assert_eq!(
            chunk::owner_of(&chunk::user("/home/a/init.lua")),
            Owner::User
        );
        assert_eq!(
            chunk::owner_of(&chunk::project(".rustbucket/init.lua")),
            Owner::Project
        );
        assert_eq!(
            chunk::owner_of(&chunk::loaded("bundled:git/", "x")),
            plugin("git")
        );
        assert_eq!(chunk::owner_of(&chunk::loaded("user:", "x")), Owner::User);
        assert_eq!(chunk::owner_of("stdlib/providers.lua"), Owner::Host);
        assert_eq!(chunk::owner_of("bundled:/x.lua"), Owner::Host);
        assert_eq!(chunk::owner_of(""), Owner::Host);
    }

    #[test]
    fn owner_keys_round_trip() {
        for owner in [Owner::Host, Owner::User, Owner::Project, plugin("a.b-c")] {
            assert_eq!(Owner::from_key(&owner.key()), owner);
        }
    }
}
