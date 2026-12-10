use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandArgKind {
    String,
    Integer,
    Boolean,
    Enum(Vec<String>),
}

/// Source of completion candidates for an argument's value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgComplete {
    /// A fixed set of values supplied at registration time
    /// (Lua: `complete = { "on", "off" }`).
    Values(Vec<String>),
    /// A named dynamic source resolved by the UI at completion time, e.g.
    /// "themes", "models", "providers", "modes" (Lua: `complete = "themes"`).
    Source(String),
}

#[derive(Clone, Debug)]
pub struct CommandArgSpec {
    pub name: String,
    pub kind: CommandArgKind,
    pub required: bool,
    pub description: Option<String>,
    /// Where the UI should pull value-completion candidates from, if any.
    pub complete: Option<ArgComplete>,
}

/// What a command does when it is typed while a turn runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DuringTurn {
    /// Wait for the turn to end, then run. The default: a command that
    /// touches the conversation must not race the turn.
    #[default]
    Queue,
    /// Run at once. For commands that only open local UI or read state.
    Run,
    /// Ask the command's Lua function, given the arguments typed. `/model`
    /// opens a picker at once and queues a switch.
    Decide(String),
}

#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub args: Vec<CommandArgSpec>,
    /// Freeform argument hint shown in autocomplete (e.g. `[pr] [priority]`).
    /// Populated from a skill's `argument-hint` frontmatter or a Lua
    /// command's `arg_hint`. Independent of the structured `args` above.
    pub arg_hint: Option<String>,
    pub palette: bool,
    pub source: String,
    pub enabled: bool,
    pub during_turn: DuringTurn,
    /// The heading help and the palette list the command under (Lua:
    /// `group = "Session"`). `None` for a command that names none.
    pub group: Option<String>,
    /// The command shows in help, the palette and the `/` list only while
    /// the link to the daemon is down (Lua: `offline_only = true`). Typed
    /// out, it runs either way.
    pub offline_only: bool,
    /// The command acts on the attached session (Lua: `session = true`): a
    /// child's view refuses it rather than change the main session from
    /// there. Every daemon command is one.
    pub session: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CommandError {
    /// A command with this name is already registered.
    NameCollision { name: String },
    /// An alias collides with a name or alias already claimed by `owner`.
    AliasCollision { alias: String, owner: String },
    /// No command or alias with this name exists.
    UnknownCommand { name: String },
    /// Could not parse an argument from the input string.
    ArgParse { reason: String },
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandError::NameCollision { name } => {
                write!(f, "command name already registered: {name}")
            }
            CommandError::AliasCollision { alias, owner } => {
                write!(f, "alias {alias:?} already claimed by command {owner:?}")
            }
            CommandError::UnknownCommand { name } => {
                write!(f, "unknown command: {name}")
            }
            CommandError::ArgParse { reason } => {
                write!(f, "argument parse error: {reason}")
            }
        }
    }
}

impl std::error::Error for CommandError {}

#[derive(Debug, Default)]
pub struct CommandRegistry {
    /// canonical name → spec
    commands: BTreeMap<String, CommandSpec>,
    /// alias / alternative name → canonical name
    alias_map: BTreeMap<String, String>,
}

impl CommandRegistry {
    /// Register a new command. Fails if the name or any alias is already taken.
    pub fn register(&mut self, spec: CommandSpec) -> Result<(), CommandError> {
        if self.commands.contains_key(&spec.name) || self.alias_map.contains_key(&spec.name) {
            return Err(CommandError::NameCollision {
                name: spec.name.clone(),
            });
        }
        for alias in &spec.aliases {
            if let Some(owner) = self
                .alias_map
                .get(alias)
                .or_else(|| self.commands.get(alias).map(|s| &s.name))
            {
                return Err(CommandError::AliasCollision {
                    alias: alias.clone(),
                    owner: owner.clone(),
                });
            }
            // Also check that the alias doesn't shadow an existing command name.
            if self.commands.contains_key(alias) {
                return Err(CommandError::AliasCollision {
                    alias: alias.clone(),
                    owner: alias.clone(),
                });
            }
        }
        for alias in &spec.aliases {
            self.alias_map.insert(alias.clone(), spec.name.clone());
        }
        self.commands.insert(spec.name.clone(), spec);
        Ok(())
    }

    /// Register or replace a command, overwriting any existing entry and alias
    /// mappings that belong to the same canonical name.
    pub fn replace(&mut self, spec: CommandSpec) {
        // Remove old alias mappings for this canonical name.
        self.alias_map
            .retain(|alias, canonical| *canonical != spec.name && *alias != spec.name);
        for alias in &spec.aliases {
            self.alias_map.insert(alias.clone(), spec.name.clone());
        }
        self.commands.insert(spec.name.clone(), spec);
    }

    /// Mark a command as disabled by name or alias.
    pub fn disable(&mut self, name: &str) -> Result<(), CommandError> {
        let canonical = self.resolve_canonical(name)?;
        if let Some(spec) = self.commands.get_mut(&canonical) {
            spec.enabled = false;
        }
        Ok(())
    }

    /// `alias` is no longer an alias of any command but `keep`. The caller
    /// holds the name, so the commands that listed it lose it.
    pub fn drop_alias_from_others(&mut self, alias: &str, keep: &str) {
        for spec in self.commands.values_mut().filter(|s| s.name != keep) {
            spec.aliases.retain(|a| a != alias);
        }
        if self.alias_map.get(alias).is_some_and(|c| c != keep) {
            self.alias_map.remove(alias);
        }
    }

    pub fn clear(&mut self) {
        self.commands.clear();
        self.alias_map.clear();
    }

    /// Resolve a name or alias to the canonical command name.
    pub fn resolve_canonical(&self, name: &str) -> Result<String, CommandError> {
        if self.commands.contains_key(name) {
            return Ok(name.to_string());
        }
        if let Some(canonical) = self.alias_map.get(name) {
            return Ok(canonical.clone());
        }
        Err(CommandError::UnknownCommand {
            name: name.to_string(),
        })
    }

    /// Return all enabled commands where `palette == true`.
    pub fn palette_entries(&self) -> Vec<&CommandSpec> {
        self.commands
            .values()
            .filter(|s| s.enabled && s.palette)
            .collect()
    }

    /// Look up a command by name or alias.
    pub fn get(&self, name: &str) -> Option<&CommandSpec> {
        let canonical = self
            .commands
            .get(name)
            .map(|_| name.to_string())
            .or_else(|| self.alias_map.get(name).cloned())?;
        self.commands.get(&canonical)
    }

    /// Remove a command and its alias mappings by canonical name. No-op if
    /// the name isn't a registered canonical command.
    pub fn remove(&mut self, name: &str) {
        if self.commands.remove(name).is_some() {
            self.alias_map.retain(|_, canonical| canonical != name);
        }
    }

    /// Canonical names of all commands whose `source` equals `source`. Used to
    /// reconcile dynamically-registered command sets (e.g. skills) against a
    /// fresh roster — names present here but absent from the roster are stale.
    pub fn names_by_source(&self, source: &str) -> Vec<String> {
        self.commands
            .values()
            .filter(|s| s.source == source)
            .map(|s| s.name.clone())
            .collect()
    }
}

/// Parse a slash-command input string into `(command_name, args)`.
///
/// Expects the leading `/` to be present. Validates that the command exists
/// in `registry`; returns `UnknownCommand` if not.
///
/// A command that declares `n` arguments gets at most `n` values: the first
/// `n - 1` are single words and the last is the rest of the line as typed,
/// so a path with a space or a title with two spaces arrives whole. A command
/// that declares none gets every word.
pub fn parse_slash(
    input: &str,
    registry: &CommandRegistry,
) -> Result<(String, Vec<String>), CommandError> {
    let body = input.strip_prefix('/').unwrap_or(input);
    let (name, rest) = match body.find(char::is_whitespace) {
        Some(at) => (&body[..at], &body[at..]),
        None => (body, ""),
    };
    if name.is_empty() {
        return Err(CommandError::ArgParse {
            reason: "empty command".to_string(),
        });
    }

    // Validate: look up the canonical name (handles aliases too).
    let canonical = registry.resolve_canonical(name)?;
    let declared = registry.get(&canonical).map_or(0, |spec| spec.args.len());
    Ok((canonical, split_args(rest, declared)))
}

/// `rest` as at most `declared` arguments, the last one keeping its inner
/// spacing. With none declared, every word.
fn split_args(rest: &str, declared: usize) -> Vec<String> {
    if declared == 0 {
        return rest.split_whitespace().map(str::to_string).collect();
    }
    let mut args = Vec::new();
    let mut rest = rest.trim();
    while !rest.is_empty() {
        if args.len() + 1 == declared {
            args.push(rest.to_string());
            break;
        }
        match rest.find(char::is_whitespace) {
            Some(at) => {
                args.push(rest[..at].to_string());
                rest = rest[at..].trim_start();
            }
            None => {
                args.push(rest.to_string());
                break;
            }
        }
    }
    args
}

impl CommandSpec {
    /// The line that says how to call the command: `/name <required>
    /// [optional]`, or the hint a command with free text gives.
    pub fn usage(&self) -> String {
        let mut out = format!("/{}", self.name);
        if self.args.is_empty() {
            if let Some(hint) = &self.arg_hint {
                out.push(' ');
                out.push_str(hint);
            }
            return out;
        }
        for arg in &self.args {
            if arg.required {
                out.push_str(&format!(" <{}>", arg.name));
            } else {
                out.push_str(&format!(" [{}]", arg.name));
            }
        }
        out
    }

    /// The first required argument the typed `args` leave out.
    pub fn missing_required(&self, args: &[String]) -> Option<(usize, &CommandArgSpec)> {
        self.args
            .iter()
            .enumerate()
            .find(|(i, arg)| arg.required && args.get(*i).is_none_or(|a| a.trim().is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn basic_spec(name: &str, aliases: Vec<&str>, palette: bool) -> CommandSpec {
        CommandSpec {
            name: name.to_string(),
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
            description: "test command".to_string(),
            args: vec![],
            arg_hint: None,
            palette,
            source: "test".to_string(),
            enabled: true,
            during_turn: DuringTurn::default(),
            group: None,
            offline_only: false,
            session: false,
        }
    }

    #[test]
    fn alias_collision_fails_on_register() {
        let mut reg = CommandRegistry::default();
        reg.register(basic_spec("foo", vec!["f"], false)).unwrap();
        // Try to register a new command that uses the alias "f" already taken by "foo".
        let err = reg
            .register(basic_spec("bar", vec!["f"], false))
            .unwrap_err();
        assert!(matches!(err, CommandError::AliasCollision { alias, .. } if alias == "f"));
    }

    fn spec_with_args(name: &str, args: &[(&str, bool)]) -> CommandSpec {
        let mut spec = basic_spec(name, vec![], true);
        spec.args = args
            .iter()
            .map(|(arg, required)| CommandArgSpec {
                name: (*arg).to_string(),
                kind: CommandArgKind::String,
                required: *required,
                description: None,
                complete: None,
            })
            .collect();
        spec
    }

    #[test]
    fn the_last_argument_keeps_its_spacing() {
        let mut reg = CommandRegistry::default();
        reg.register(spec_with_args("rename", &[("title", true)]))
            .unwrap();
        reg.register(spec_with_args("jobs", &[("action", false), ("id", false)]))
            .unwrap();
        reg.register(basic_spec("exit", vec![], true)).unwrap();
        let (_, args) = parse_slash("/rename  my   title  ", &reg).unwrap();
        assert_eq!(args, vec!["my   title"]);
        let (_, args) = parse_slash("/jobs kill  a  b", &reg).unwrap();
        assert_eq!(args, vec!["kill", "a  b"]);
        let (_, args) = parse_slash("/exit  now   please", &reg).unwrap();
        assert_eq!(args, vec!["now", "please"]);
        let (_, args) = parse_slash("/rename", &reg).unwrap();
        assert!(args.is_empty());
    }

    #[test]
    fn usage_marks_required_and_optional_arguments() {
        let spec = spec_with_args("x", &[("a", true), ("b", false)]);
        assert_eq!(spec.usage(), "/x <a> [b]");
        assert_eq!(spec.missing_required(&[]).unwrap().1.name, "a");
        assert!(spec.missing_required(&["v".into()]).is_none());
        assert!(spec.missing_required(&[" ".into()]).is_some());
    }

    #[test]
    fn parse_slash_unknown_returns_error() {
        let reg = CommandRegistry::default();
        let err = parse_slash("/bogus", &reg).unwrap_err();
        assert!(matches!(err, CommandError::UnknownCommand { name } if name == "bogus"));
    }

    #[test]
    fn palette_entries_only_enabled_palette_true() {
        let mut reg = CommandRegistry::default();
        reg.register(basic_spec("vis", vec![], true)).unwrap();
        reg.register(basic_spec("hidden", vec![], false)).unwrap();

        let mut disabled = basic_spec("dis", vec![], true);
        disabled.enabled = false;
        reg.replace(disabled);

        let entries: Vec<&str> = reg
            .palette_entries()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(entries.contains(&"vis"), "vis should appear");
        assert!(!entries.contains(&"hidden"), "hidden should not appear");
        assert!(!entries.contains(&"dis"), "disabled should not appear");
    }

    #[test]
    fn parse_slash_with_valid_command_and_args() {
        let mut reg = CommandRegistry::default();
        reg.register(basic_spec("model", vec!["m"], false)).unwrap();

        let (name, args) = parse_slash("/model claude-3", &reg).unwrap();
        assert_eq!(name, "model");
        assert_eq!(args, vec!["claude-3"]);
    }

    #[test]
    fn parse_slash_via_alias() {
        let mut reg = CommandRegistry::default();
        reg.register(basic_spec("model", vec!["m"], false)).unwrap();

        let (name, _) = parse_slash("/m claude-3", &reg).unwrap();
        assert_eq!(name, "model");
    }
}
