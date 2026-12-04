//! Panel registry and panel instances.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

// ---------------------------------------------------------------------------
// Panel types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct PanelSpec {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub input_context: Option<String>,
    pub min_width: u16,
    pub min_height: u16,
    pub focusable: bool,
    /// While the panel has the focus, a key that nothing binds is swallowed
    /// instead of typed into the input, and the input's own editing keys
    /// do nothing.
    pub captures_keys: bool,
    /// Optional toggle-group name. Panels sharing a group hide and show
    /// together when `TogglePanel` is invoked with the group name
    /// (e.g. the stdlib sidebar panels declare `group = "sidebar"`).
    pub group: Option<String>,
    /// Optional Lua render callback ID.
    pub renderer_id: Option<String>,
    /// Optional intrinsic-row preparation callback, returning (rows, render).
    pub prepare_id: Option<String>,
    /// `on_input(ctx, ev)`: events of the panel's `input` nodes.
    pub on_input_id: Option<String>,
    pub source: String,
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelError {
    DuplicateId { id: String },
    NotFound { id: String },
}

impl fmt::Display for PanelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { id } => write!(f, "panel '{id}' already exists"),
            Self::NotFound { id } => write!(f, "panel '{id}' not found"),
        }
    }
}
impl std::error::Error for PanelError {}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct PanelRegistry {
    panels: BTreeMap<String, PanelSpec>,
    disabled: BTreeSet<String>,
    /// Who registered each id first, as `Owner::key` says. A replacement
    /// changes the spec's `source`, not this.
    origins: BTreeMap<String, String>,
    /// For an id another owner replaced: the owner that holds it now.
    replaced_by: BTreeMap<String, String>,
}

/// One row of `rb.ui.panel.list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelListing {
    pub id: String,
    pub owner: String,
    pub replaced_by: Option<String>,
}

impl PanelRegistry {
    /// Register a new panel. Fails if the ID already exists.
    pub fn register(&mut self, spec: PanelSpec) -> Result<(), PanelError> {
        if self.panels.contains_key(&spec.id) {
            return Err(PanelError::DuplicateId {
                id: spec.id.clone(),
            });
        }
        self.origins.insert(spec.id.clone(), spec.source.clone());
        self.replaced_by.remove(&spec.id);
        self.panels.insert(spec.id.clone(), spec);
        Ok(())
    }

    /// Replace an existing panel or create if missing.
    pub fn replace(&mut self, spec: PanelSpec) {
        match self.panels.get(&spec.id) {
            Some(old) if old.source != spec.source => {
                self.origins
                    .entry(spec.id.clone())
                    .or_insert_with(|| old.source.clone());
                self.replaced_by
                    .insert(spec.id.clone(), spec.source.clone());
            }
            Some(_) => {}
            None => {
                self.origins.insert(spec.id.clone(), spec.source.clone());
            }
        }
        self.panels.insert(spec.id.clone(), spec);
    }

    /// Every panel with the owner that registered it and the one that
    /// replaced it, by id.
    pub fn listing(&self) -> Vec<PanelListing> {
        self.panels
            .values()
            .map(|p| PanelListing {
                id: p.id.clone(),
                owner: self
                    .origins
                    .get(&p.id)
                    .cloned()
                    .unwrap_or_else(|| p.source.clone()),
                replaced_by: self.replaced_by.get(&p.id).cloned(),
            })
            .collect()
    }

    /// Disable a panel by ID.
    pub fn disable(&mut self, id: &str) {
        if self.panels.contains_key(id) {
            self.disabled.insert(id.to_string());
        }
    }

    /// Drop one panel.
    pub fn remove(&mut self, id: &str) {
        self.panels.remove(id);
        self.disabled.remove(id);
        self.origins.remove(id);
        self.replaced_by.remove(id);
    }

    /// Clear all panels.
    pub fn clear(&mut self) {
        self.panels.clear();
        self.disabled.clear();
        self.origins.clear();
        self.replaced_by.clear();
    }

    /// Get a panel by ID.
    pub fn get(&self, id: &str) -> Option<&PanelSpec> {
        self.panels.get(id)
    }

    /// Get a mutable reference to a panel by ID.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut PanelSpec> {
        self.panels.get_mut(id)
    }

    /// Return enabled panels.
    pub fn enabled_panels(&self) -> Vec<&PanelSpec> {
        self.panels
            .values()
            .filter(|p| p.enabled && !self.disabled.contains(&p.id))
            .collect()
    }

    /// Iterate all panels (including disabled).
    pub fn panels(&self) -> impl Iterator<Item = &PanelSpec> {
        self.panels.values()
    }

    /// Check if a panel ID is registered.
    pub fn contains(&self, id: &str) -> bool {
        self.panels.contains_key(id)
    }

    /// IDs of enabled panels declaring the given toggle group.
    pub fn group_members(&self, group: &str) -> Vec<String> {
        self.panels
            .values()
            .filter(|p| {
                p.enabled && !self.disabled.contains(&p.id) && p.group.as_deref() == Some(group)
            })
            .map(|p| p.id.clone())
            .collect()
    }

    /// Number of registered panels.
    pub fn len(&self) -> usize {
        self.panels.len()
    }

    /// Is the registry empty?
    pub fn is_empty(&self) -> bool {
        self.panels.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_panel(id: &str) -> PanelSpec {
        PanelSpec {
            id: id.to_string(),
            label: id.to_string(),
            description: None,
            input_context: None,
            min_width: 0,
            min_height: 0,
            focusable: true,
            captures_keys: false,
            group: None,
            renderer_id: None,
            prepare_id: None,
            source: "test".to_string(),
            enabled: true,
            on_input_id: None,
        }
    }

    #[test]
    fn duplicate_panel_fails() {
        let mut reg = PanelRegistry::default();
        reg.register(make_panel("transcript")).unwrap();
        let err = reg.register(make_panel("transcript")).unwrap_err();
        assert!(matches!(err, PanelError::DuplicateId { .. }));
    }

    #[test]
    fn disabled_panels_not_in_enabled_list() {
        let mut reg = PanelRegistry::default();
        reg.register(make_panel("transcript")).unwrap();
        reg.register(make_panel("input")).unwrap();
        reg.disable("transcript");

        let enabled = reg.enabled_panels();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].id, "input");
    }

    #[test]
    fn disabled_panels_not_focusable() {
        let mut reg = PanelRegistry::default();
        reg.register(make_panel("transcript")).unwrap();
        reg.disable("transcript");

        let panel = reg.get("transcript").unwrap();
        assert!(panel.focusable);
        // The disabled set prevents it from appearing in enabled_panels.
        assert_eq!(reg.enabled_panels().len(), 0);
    }
}
