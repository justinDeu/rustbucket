//! The daemon commands and those scripts register for a session: Lua
//! commands (`rb.commands.register`) and prompt files (`commands/*.md`).
//!
//! The session's Lua VM fills the registry while it loads. The engine reads
//! it when a client lists or runs commands, and merges it with the sources
//! the registry does not hold: the skills on disk and the
//! prompts of the session's MCP servers (see `catalog`).

use rb_schema::ipc::CommandComplete;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// One declared argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: String,
    pub required: bool,
    pub description: Option<String>,
    pub complete: Option<CommandComplete>,
}

/// What a command says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandSpec {
    pub description: String,
    pub args: Vec<ArgSpec>,
    pub arg_hint: Option<String>,
    pub aliases: Vec<String>,
    pub hidden: bool,
}

/// What running a command does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// The daemon's session timers and messaging permissions.
    Loop,
    Peers,
    /// A Lua function, kept by the VM's `rb.commands` binding under the
    /// command's full name.
    Lua,
    /// The text of a prompt file. `$ARGUMENTS` and `$1`..`$9` in it take the
    /// arguments, and it goes to the model as the user's message.
    Prompt {
        body: String,
    },
}

/// A registered command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registered {
    /// `<plugin>:<local>` for a plugin's command, the bare name for the
    /// user's and the project's.
    pub name: String,
    /// The plugin that owns the command, when one does.
    pub plugin: Option<String>,
    /// The name without the plugin.
    pub local: String,
    /// Who registered it: `host`, `user`, `project`, `plugin:<name>`.
    pub owner: String,
    pub spec: CommandSpec,
    pub action: Action,
}

impl Registered {
    pub fn is_lua(&self) -> bool {
        self.action == Action::Lua
    }
}

/// Why a registration or removal was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryError(pub String);

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RegistryError {}

#[derive(Debug, Default)]
pub struct CommandRegistry {
    entries: Vec<Registered>,
    /// Full names the user's files switched off, whatever source they come
    /// from. A name here resolves to nothing and is not listed.
    disabled: BTreeSet<String>,
}

/// A registry shared between the VM's bindings and the engine.
pub type SharedRegistry = Arc<Mutex<CommandRegistry>>;

impl CommandRegistry {
    /// Add the daemon commands after the user's own definitions have had
    /// first choice of names, before resolving deferred disables.
    pub(crate) fn daemon_commands(&mut self) {
        for (name, action, description, hint, choices) in [
            (
                "loop",
                Action::Loop,
                "Repeat a prompt in this session",
                "<interval> <prompt> | list | cancel <id|all>",
                ["list", "cancel"],
            ),
            (
                "peers",
                Action::Peers,
                "List or revoke two-way agent messaging permissions",
                "[list | revoke <session-id|all>]",
                ["list", "revoke"],
            ),
        ] {
            if !self.entries.iter().any(|entry| {
                entry.name == name || entry.spec.aliases.iter().any(|alias| alias == name)
            }) {
                self.entries.push(Registered {
                    name: name.into(),
                    local: name.into(),
                    owner: "host".into(),
                    plugin: None,
                    action,
                    spec: CommandSpec {
                        description: description.into(),
                        arg_hint: Some(hint.into()),
                        args: vec![ArgSpec {
                            name: "action".into(),
                            required: false,
                            description: None,
                            complete: Some(CommandComplete::Values(
                                choices.map(String::from).into(),
                            )),
                        }],
                        ..Default::default()
                    },
                });
            }
        }
    }

    /// Add `entry`. The same name from the same owner replaces the earlier
    /// entry. Another owner's name is refused, and so is an alias that
    /// another command already answers to.
    pub fn register(&mut self, entry: Registered) -> Result<(), RegistryError> {
        if let Some(existing) = self.entries.iter().find(|e| e.name == entry.name)
            && existing.owner != entry.owner
        {
            return Err(RegistryError(format!(
                "command {} is already registered by {}",
                entry.name, existing.owner
            )));
        }
        for alias in &entry.spec.aliases {
            let taken = self.entries.iter().find(|e| {
                e.name != entry.name && (e.name == *alias || e.spec.aliases.contains(alias))
            });
            if let Some(other) = taken {
                return Err(RegistryError(format!(
                    "the alias {alias:?} already belongs to command {}",
                    other.name
                )));
            }
            if *alias == entry.name {
                return Err(RegistryError(format!(
                    "the alias {alias:?} is the command's own name"
                )));
            }
        }
        match self.entries.iter().position(|e| e.name == entry.name) {
            Some(at) => self.entries[at] = entry,
            None => self.entries.push(entry),
        }
        Ok(())
    }

    /// Remove the command `name`. `by` is the owner asking: a command is
    /// removed by its own owner, and by the user's or the project's files,
    /// which may remove any. Returns whether one was removed.
    pub fn unregister(&mut self, name: &str, by: &str) -> Result<bool, RegistryError> {
        let Some(at) = self.entries.iter().position(|e| e.name == name) else {
            return Ok(false);
        };
        let owner = &self.entries[at].owner;
        if owner != by && !matches!(by, "user" | "project") {
            return Err(RegistryError(format!(
                "command {name} belongs to {owner}, not to {by}"
            )));
        }
        self.entries.remove(at);
        Ok(true)
    }

    /// Switch off the command `name`, from whichever source. `known` says
    /// the name is one a source offers: only a name the registry holds or a
    /// source lists can be switched off. The same ownership rule as
    /// [`unregister`](Self::unregister) applies to a registered command, and
    /// only the user's and the project's files may switch off another
    /// source's.
    pub fn disable(&mut self, name: &str, by: &str) -> Result<(), RegistryError> {
        if let Some(entry) = self.entries.iter().find(|e| e.name == name) {
            if entry.owner != by && !matches!(by, "user" | "project") {
                return Err(RegistryError(format!(
                    "command {name} belongs to {}, not to {by}",
                    entry.owner
                )));
            }
        } else if !matches!(by, "user" | "project") {
            return Err(RegistryError(format!(
                "only the user's and the project's files switch off {name}, which is not theirs"
            )));
        }
        self.disabled.insert(name.to_string());
        Ok(())
    }

    pub fn is_disabled(&self, name: &str) -> bool {
        self.disabled.contains(name)
    }

    pub fn disabled(&self) -> impl Iterator<Item = &str> {
        self.disabled.iter().map(String::as_str)
    }

    /// The registered commands, in registration order.
    pub fn entries(&self) -> &[Registered] {
        &self.entries
    }

    pub fn get(&self, name: &str) -> Option<&Registered> {
        self.entries.iter().find(|e| e.name == name)
    }
}

/// The argument sources a client completes from by name.
pub const NAMED_SOURCES: &[&str] = &["files", "agents", "skills", "models"];

/// `<plugin>:<local>`, or the bare name.
pub fn full_name(plugin: Option<&str>, local: &str) -> String {
    match plugin {
        Some(plugin) => format!("{plugin}:{local}"),
        None => local.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, owner: &str) -> Registered {
        Registered {
            name: name.to_string(),
            plugin: owner.strip_prefix("plugin:").map(str::to_string),
            local: name.to_string(),
            owner: owner.to_string(),
            spec: CommandSpec::default(),
            action: Action::Lua,
        }
    }

    #[test]
    fn the_same_owner_replaces_and_another_is_refused() {
        let mut registry = CommandRegistry::default();
        registry.register(entry("a:x", "plugin:a")).unwrap();
        let mut again = entry("a:x", "plugin:a");
        again.spec.description = "second".into();
        registry.register(again).unwrap();
        assert_eq!(registry.entries().len(), 1);
        assert_eq!(registry.get("a:x").unwrap().spec.description, "second");
        let err = registry.register(entry("a:x", "user")).unwrap_err();
        assert!(err.0.contains("already registered by plugin:a"), "{err}");
    }

    #[test]
    fn an_alias_another_command_has_is_refused() {
        let mut registry = CommandRegistry::default();
        let mut first = entry("one", "user");
        first.spec.aliases = vec!["o".into()];
        registry.register(first).unwrap();
        let mut second = entry("two", "user");
        second.spec.aliases = vec!["o".into()];
        assert!(registry.register(second).is_err());
        let mut third = entry("three", "user");
        third.spec.aliases = vec!["one".into()];
        assert!(registry.register(third).is_err());
    }

    #[test]
    fn removal_and_disabling_follow_ownership() {
        let mut registry = CommandRegistry::default();
        registry.register(entry("a:x", "plugin:a")).unwrap();
        assert!(registry.unregister("a:x", "plugin:b").is_err());
        assert!(registry.disable("a:x", "plugin:b").is_err());
        assert!(
            registry.disable("compact", "plugin:b").is_err(),
            "a plugin cannot switch off a command that is not its own"
        );
        registry.disable("a:x", "plugin:a").unwrap();
        registry.disable("compact", "user").unwrap();
        assert!(registry.is_disabled("a:x") && registry.is_disabled("compact"));
        assert_eq!(registry.unregister("a:x", "user"), Ok(true));
        assert_eq!(registry.unregister("a:x", "user"), Ok(false));
    }
}
