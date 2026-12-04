//! Who runs a session's turns: the backend table, keyed by the kind of the
//! session's provider entry.

use rb_agent::backend::{NativeLoop, TurnBackend};
use std::collections::HashMap;
use std::sync::Arc;

/// The backends a host registered, by provider kind. A kind with no entry
/// runs [`NativeLoop`].
#[derive(Clone)]
pub struct TurnBackends {
    by_kind: HashMap<String, Arc<dyn TurnBackend>>,
    native: Arc<dyn TurnBackend>,
}

impl Default for TurnBackends {
    fn default() -> Self {
        Self {
            by_kind: HashMap::new(),
            native: Arc::new(NativeLoop),
        }
    }
}

impl TurnBackends {
    /// Run the turns of sessions whose provider entry has kind `kind` on
    /// `backend`. A second backend for the same kind replaces the first.
    pub fn register(&mut self, kind: &str, backend: Arc<dyn TurnBackend>) {
        self.by_kind.insert(kind.to_string(), backend);
    }

    /// The backend for a session whose provider entry has kind `kind`, or
    /// the one for a session whose provider is not in the registry (`None`).
    pub fn for_kind(&self, kind: Option<&str>) -> Arc<dyn TurnBackend> {
        kind.and_then(|kind| self.by_kind.get(kind))
            .unwrap_or(&self.native)
            .clone()
    }
}
