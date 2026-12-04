//! The tools a host offers, by layer, and the snapshot a session runs with.

use crate::Tool;
use rb_schema::registry::Layered;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Every tool a host registered, by layer: built-in, plugin and Lua, MCP,
/// session. See [`rb_schema::registry`] for the rules.
pub type ToolRegistry = Layered<Arc<dyn Tool>>;

/// The tools in force at one moment, by name. A session takes one after it
/// opens and runs every turn with it, so the tool list stays stable for the
/// provider's cache. Cloning is cheap.
#[derive(Clone, Default)]
pub struct ToolSet(Arc<BTreeMap<String, Arc<dyn Tool>>>);

impl ToolSet {
    /// The tools in force in `registry` now.
    pub fn snapshot(registry: &ToolRegistry) -> Self {
        Self(Arc::new(
            registry
                .iter()
                .map(|(name, tool, _)| (name.to_string(), tool.clone()))
                .collect(),
        ))
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.0.get(name)
    }

    /// The tools, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Arc<dyn Tool>)> {
        self.0.iter().map(|(name, tool)| (name.as_str(), tool))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// A set of these tools, each under its descriptor's name, for a host that
/// builds the set by hand.
impl FromIterator<Arc<dyn Tool>> for ToolSet {
    fn from_iter<I: IntoIterator<Item = Arc<dyn Tool>>>(tools: I) -> Self {
        Self(Arc::new(
            tools
                .into_iter()
                .map(|tool| (tool.descriptor().name.clone(), tool))
                .collect(),
        ))
    }
}
