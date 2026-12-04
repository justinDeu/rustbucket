use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiDiagnosticKind {
    ConfigLoad,
    RegistryConflict,
    MissingReference,
    RendererError,
    RendererTimeout,
    KeymapConflict,
    CommandConflict,
    UnknownCommand,
    UnknownEvent,
    /// A function a plugin or the user handed over failed when the UI called
    /// it: an event handler, a modal's `render`, a picker's `items`, ...
    CallbackError,
    /// The files the UI was built from changed. The UI never rebuilds itself
    /// mid-session: a restart picks the change up.
    ConfigStale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiDiagnostic {
    pub kind: UiDiagnosticKind,
    pub severity: UiDiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
    pub registry_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct UiDiagnostics {
    items: Vec<UiDiagnostic>,
    /// Cached serialization of `items`, mirroring the snapshot cache in
    /// `CachedSnapshot`. The draw path converts diagnostics to a Lua table once
    /// per frame; the list changes rarely, so re-serializing every frame is
    /// waste. `push` is the only mutator, so it is the only dirty source.
    dirty: bool,
    cached: Option<serde_json::Value>,
    /// Bumped at every change, so a mirror copies the list only when it moved.
    version: u64,
}

impl UiDiagnostics {
    pub fn push(&mut self, diagnostic: UiDiagnostic) {
        self.items.push(diagnostic);
        self.dirty = true;
        self.version += 1;
    }

    /// Forget the findings of one kind. A successful load replaces what the
    /// load before it reported, so a reload does not stack its warnings.
    pub fn clear_kind(&mut self, kind: UiDiagnosticKind) {
        self.items.retain(|item| item.kind != kind);
        self.dirty = true;
        self.version += 1;
    }

    /// Changes with every `push` and `clear_kind`.
    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn all(&self) -> &[UiDiagnostic] {
        &self.items
    }

    /// Serialize the diagnostics list, reusing the cached `Value` until the next
    /// `push`.
    pub fn serialized(&mut self) -> &serde_json::Value {
        if self.dirty || self.cached.is_none() {
            self.cached = Some(serde_json::to_value(&self.items).unwrap_or_default());
            self.dirty = false;
        }
        self.cached
            .as_ref()
            .expect("cached value populated above when needed")
    }

    pub fn has_errors(&self) -> bool {
        self.items
            .iter()
            .any(|item| item.severity == UiDiagnosticSeverity::Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_diagnostic(severity: UiDiagnosticSeverity) -> UiDiagnostic {
        UiDiagnostic {
            kind: UiDiagnosticKind::ConfigLoad,
            severity,
            message: "test".to_string(),
            source: None,
            registry_id: None,
        }
    }

    #[test]
    fn push_preserves_insertion_order() {
        let mut diags = UiDiagnostics::default();
        diags.push(make_diagnostic(UiDiagnosticSeverity::Info));
        diags.push(make_diagnostic(UiDiagnosticSeverity::Warning));
        diags.push(make_diagnostic(UiDiagnosticSeverity::Error));

        let all = diags.all();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].severity, UiDiagnosticSeverity::Info);
        assert_eq!(all[1].severity, UiDiagnosticSeverity::Warning);
        assert_eq!(all[2].severity, UiDiagnosticSeverity::Error);
    }

    #[test]
    fn has_errors_is_false_until_error_added() {
        let mut diags = UiDiagnostics::default();
        assert!(!diags.has_errors());

        diags.push(make_diagnostic(UiDiagnosticSeverity::Info));
        assert!(!diags.has_errors());

        diags.push(make_diagnostic(UiDiagnosticSeverity::Warning));
        assert!(!diags.has_errors());

        diags.push(make_diagnostic(UiDiagnosticSeverity::Error));
        assert!(diags.has_errors());
    }
}
