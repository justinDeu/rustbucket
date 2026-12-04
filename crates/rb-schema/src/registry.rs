//! One registry container for every extension point: named entries by
//! layer, the highest layer winning, iterated by name.
//!
//! Tools, providers and the engine's own registries all hold their entries
//! in a [`Layered`], so the rules are the same everywhere. A name registered
//! twice in one layer is an error unless the caller asks to replace it, and
//! a higher layer shadows a lower one only when asked, so a built-in is never
//! shadowed by accident.
//!
//! Taking the place of an entry another owner registered is privileged
//! (plugins A5): every registration carries a [`Grant`], and a plugin's
//! replacement of another owner's entry stands only when the user approved
//! the grant that names it.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Where an entry comes from, lowest first. A higher layer wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Builtin,
    Plugin,
    User,
    Project,
    Injected,
    Session,
}

/// Who registered an entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub layer: Layer,
    /// The plugin that registered it, for an entry a plugin made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    /// Where it was defined, such as a file, when that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Origin {
    /// An origin in `layer` with no plugin and no source.
    pub fn new(layer: Layer) -> Self {
        Self {
            layer,
            plugin: None,
            source: None,
        }
    }
}

impl Origin {
    /// Whether `self` and `other` belong to the same owner: the same layer
    /// and the same plugin.
    pub fn same_owner(&self, other: &Origin) -> bool {
        self.layer == other.layer && self.plugin == other.plugin
    }
}

/// Whether a registration may take the place of an entry already there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replace {
    No,
    Yes,
}

/// What a registration may take over from another owner (plugins A5, 6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant<'a> {
    /// The host, the user's own files or a trusted project: their
    /// replacements need no grant.
    Owner,
    /// A plugin: it may take over only the names its approved grant lists.
    Approved(&'a [String]),
}

impl Grant<'_> {
    /// A plugin with no approved grant for the registry.
    pub const NONE: Grant<'static> = Grant::Approved(&[]);

    /// Whether the grant covers `name`.
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Grant::Owner => true,
            Grant::Approved(names) => names.iter().any(|n| n == name),
        }
    }
}

/// A registration the registry refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    /// The name is taken in the same layer.
    Duplicate {
        name: String,
        existing: Box<Origin>,
        new: Box<Origin>,
    },
    /// The name exists in a lower layer and the caller did not ask to shadow
    /// it.
    Shadows {
        name: String,
        existing: Box<Origin>,
        new: Box<Origin>,
    },
    /// A plugin would take the place of another owner's entry without an
    /// approved grant naming it.
    NeedsGrant {
        name: String,
        existing: Box<Origin>,
        new: Box<Origin>,
    },
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Duplicate {
                name,
                existing,
                new,
            } => write!(
                f,
                "{name} is already registered by {} and {} registered it again",
                describe(existing),
                describe(new)
            ),
            Self::Shadows {
                name,
                existing,
                new,
            } => write!(
                f,
                "{name} from {} would shadow the one from {} without asking to replace it",
                describe(new),
                describe(existing)
            ),
            Self::NeedsGrant {
                name,
                existing,
                new,
            } => write!(
                f,
                "{name} from {} would take the place of the one from {} without an approved grant naming it",
                describe(new),
                describe(existing)
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

fn describe(origin: &Origin) -> String {
    let mut text = format!("{:?}", origin.layer).to_lowercase();
    if let Some(plugin) = &origin.plugin {
        text.push_str(&format!(" plugin {plugin}"));
    }
    if let Some(source) = &origin.source {
        text.push_str(&format!(" ({source})"));
    }
    text
}

/// Named entries by layer. For each name the entry of the highest layer is
/// the one in force, unless the name is disabled.
#[derive(Clone, Debug)]
pub struct Layered<V> {
    /// Each name's entries, sorted by layer, at most one per layer.
    entries: BTreeMap<String, Vec<(Origin, V)>>,
    disabled: BTreeSet<String>,
}

impl<V> Default for Layered<V> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            disabled: BTreeSet::new(),
        }
    }
}

impl<V> Layered<V> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `value` under `name`. Taking a name in the same layer, or
    /// shadowing an entry of a lower layer, needs [`Replace::Yes`], and when
    /// that entry is another owner's, a `grant` that covers `name`. An entry
    /// below one already in a higher layer is kept and stays shadowed.
    pub fn register(
        &mut self,
        name: &str,
        value: V,
        origin: Origin,
        replace: Replace,
        grant: Grant<'_>,
    ) -> Result<(), RegistryError> {
        let entries = self.entries.entry(name.to_string()).or_default();
        let same_layer = entries.iter().position(|(o, _)| o.layer == origin.layer);
        // The entry this one takes the place of: the one in its own layer, or
        // the one in force below it.
        let taken = match same_layer {
            Some(index) => Some(&entries[index].0),
            None => entries
                .last()
                .map(|(top, _)| top)
                .filter(|top| top.layer < origin.layer),
        };
        if let Some(existing) = taken {
            if replace == Replace::No {
                let (existing, new) = (Box::new(existing.clone()), Box::new(origin));
                let name = name.to_string();
                return Err(match same_layer {
                    Some(_) => RegistryError::Duplicate {
                        name,
                        existing,
                        new,
                    },
                    None => RegistryError::Shadows {
                        name,
                        existing,
                        new,
                    },
                });
            }
            if !existing.same_owner(&origin) && !grant.allows(name) {
                return Err(RegistryError::NeedsGrant {
                    name: name.to_string(),
                    existing: Box::new(existing.clone()),
                    new: Box::new(origin),
                });
            }
        }
        if let Some(index) = same_layer {
            entries[index] = (origin, value);
            return Ok(());
        }
        let at = entries
            .iter()
            .position(|(o, _)| o.layer > origin.layer)
            .unwrap_or(entries.len());
        entries.insert(at, (origin, value));
        Ok(())
    }

    /// Take `name` out of force, whatever layer holds it.
    pub fn disable(&mut self, name: &str) {
        self.disabled.insert(name.to_string());
    }

    /// The entry in force for `name`: the highest layer's.
    pub fn get(&self, name: &str) -> Option<&V> {
        self.top(name).map(|(_, value)| value)
    }

    /// Who registered the entry in force for `name`.
    pub fn origin(&self, name: &str) -> Option<&Origin> {
        self.top(name).map(|(origin, _)| origin)
    }

    /// Every entry in force, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &V, &Origin)> {
        self.entries
            .iter()
            .filter(|(name, _)| !self.disabled.contains(*name))
            .filter_map(|(name, entries)| {
                entries
                    .last()
                    .map(|(origin, value)| (name.as_str(), value, origin))
            })
    }

    /// Entries a higher layer shadows, sorted by name, then layer.
    pub fn shadowed(&self) -> Vec<(&str, &Origin)> {
        self.entries
            .iter()
            .flat_map(|(name, entries)| {
                let below = entries.len().saturating_sub(1);
                entries[..below]
                    .iter()
                    .map(move |(origin, _)| (name.as_str(), origin))
            })
            .collect()
    }

    fn top(&self, name: &str) -> Option<&(Origin, V)> {
        if self.disabled.contains(name) {
            return None;
        }
        self.entries.get(name).and_then(|entries| entries.last())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(layer: Layer) -> Origin {
        Origin::new(layer)
    }

    #[test]
    fn the_highest_layer_wins() {
        let mut reg = Layered::new();
        reg.register("t", 1, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap();
        reg.register("t", 2, origin(Layer::User), Replace::Yes, Grant::Owner)
            .unwrap();
        assert_eq!(reg.get("t"), Some(&2));
        assert_eq!(reg.origin("t").map(|o| o.layer), Some(Layer::User));
        assert_eq!(reg.shadowed(), vec![("t", &origin(Layer::Builtin))]);
    }

    #[test]
    fn a_name_taken_in_the_same_layer_is_refused_unless_replaced() {
        let mut reg = Layered::new();
        reg.register("t", 1, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap();
        let err = reg
            .register("t", 2, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
        assert_eq!(reg.get("t"), Some(&1));
        reg.register("t", 3, origin(Layer::Builtin), Replace::Yes, Grant::Owner)
            .unwrap();
        assert_eq!(reg.get("t"), Some(&3));
        assert!(reg.shadowed().is_empty());
    }

    #[test]
    fn a_higher_layer_shadows_only_when_asked() {
        let mut reg = Layered::new();
        reg.register("t", 1, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap();
        let err = reg
            .register("t", 2, origin(Layer::Plugin), Replace::No, Grant::Owner)
            .unwrap_err();
        assert!(matches!(err, RegistryError::Shadows { .. }), "{err}");
        assert_eq!(reg.get("t"), Some(&1));
    }

    #[test]
    fn a_lower_layer_registered_later_stays_shadowed() {
        let mut reg = Layered::new();
        reg.register("t", 2, origin(Layer::Session), Replace::No, Grant::Owner)
            .unwrap();
        reg.register("t", 1, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap();
        assert_eq!(reg.get("t"), Some(&2));
    }

    #[test]
    fn iteration_is_by_name_and_skips_disabled_entries() {
        let mut reg = Layered::new();
        for name in ["c", "a", "b"] {
            reg.register(
                name,
                name.len(),
                origin(Layer::Builtin),
                Replace::No,
                Grant::Owner,
            )
            .unwrap();
        }
        reg.disable("b");
        let names: Vec<&str> = reg.iter().map(|(name, _, _)| name).collect();
        assert_eq!(names, vec!["a", "c"]);
        assert_eq!(reg.get("b"), None);
    }

    fn plugin(name: &str) -> Origin {
        Origin {
            layer: Layer::Plugin,
            plugin: Some(name.to_string()),
            source: None,
        }
    }

    #[test]
    fn a_plugin_takes_another_owners_entry_only_with_a_grant_naming_it() {
        let mut reg = Layered::new();
        reg.register("t", 1, origin(Layer::Builtin), Replace::No, Grant::Owner)
            .unwrap();
        let err = reg
            .register("t", 2, plugin("p"), Replace::Yes, Grant::NONE)
            .unwrap_err();
        assert!(matches!(err, RegistryError::NeedsGrant { .. }), "{err}");
        assert!(err.to_string().contains("plugin p"), "{err}");
        assert_eq!(reg.get("t"), Some(&1));
        let other = ["u".to_string()];
        assert!(
            reg.register("t", 2, plugin("p"), Replace::Yes, Grant::Approved(&other))
                .is_err(),
            "a grant for another name does not cover it"
        );
        let named = ["t".to_string()];
        reg.register("t", 2, plugin("p"), Replace::Yes, Grant::Approved(&named))
            .unwrap();
        assert_eq!(reg.get("t"), Some(&2));
    }

    #[test]
    fn a_plugin_replaces_its_own_entry_and_the_user_replaces_any() {
        let mut reg = Layered::new();
        reg.register("t", 1, plugin("p"), Replace::No, Grant::NONE)
            .unwrap();
        reg.register("t", 2, plugin("p"), Replace::Yes, Grant::NONE)
            .unwrap();
        assert_eq!(reg.get("t"), Some(&2));
        let err = reg
            .register("t", 3, plugin("q"), Replace::Yes, Grant::NONE)
            .unwrap_err();
        assert!(matches!(err, RegistryError::NeedsGrant { .. }), "{err}");
        reg.register("t", 4, origin(Layer::User), Replace::Yes, Grant::Owner)
            .unwrap();
        assert_eq!(reg.get("t"), Some(&4));
    }
}
