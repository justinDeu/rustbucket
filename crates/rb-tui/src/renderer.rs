//! Transcript and block renderer registry.
//!
//! Renderers map content block kinds to Lua render functions
//! (or Rust built-in error renderers as fallback).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

// ---------------------------------------------------------------------------
// Renderer types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RendererSpec {
    pub id: String,
    pub label: String,
    /// Lua callback ID for the render function, if Lua-owned.
    pub callback_id: Option<String>,
    /// Fallback built-in renderer type.
    pub builtin: BuiltinRenderer,
    pub source: String,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinRenderer {
    TranscriptText,
    TranscriptThinking,
    ToolUse,
    ToolResult,
    TeamMessage,
    RunEvent,
    PipelineEvent,
    Approval,
    Json,
    Error,
}

// ---------------------------------------------------------------------------
// Failure tracking
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct RendererFailureState {
    pub consecutive_failures: u32,
    pub last_error: String,
    pub disabled_for_this_build: bool,
}

impl RendererFailureState {
    /// Threshold before disabling a renderer.
    const DISABLE_THRESHOLD: u32 = 3;

    pub fn record_failure(&mut self, error: String) {
        self.consecutive_failures += 1;
        self.last_error = error;
        if self.consecutive_failures >= Self::DISABLE_THRESHOLD {
            self.disabled_for_this_build = true;
        }
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_error.clear();
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RendererError {
    DuplicateId { id: String },
    NotFound { id: String },
    Disabled { id: String },
}

impl fmt::Display for RendererError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { id } => write!(f, "renderer '{id}' already exists"),
            Self::NotFound { id } => write!(f, "renderer '{id}' not found"),
            Self::Disabled { id } => write!(f, "renderer '{id}' is disabled"),
        }
    }
}
impl std::error::Error for RendererError {}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct RendererRegistry {
    renderers: BTreeMap<String, RendererSpec>,
    disabled: BTreeSet<String>,
    failures: BTreeMap<String, RendererFailureState>,
    generation: u64,
}

impl RendererRegistry {
    /// Register a new renderer. Fails if ID exists.
    pub fn register(&mut self, spec: RendererSpec) -> Result<(), RendererError> {
        if self.renderers.contains_key(&spec.id) {
            return Err(RendererError::DuplicateId {
                id: spec.id.clone(),
            });
        }
        self.renderers.insert(spec.id.clone(), spec);
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    /// Replace an existing renderer (or create if missing). A disable stays:
    /// `init.lua` turning a renderer off is not undone by a plugin that
    /// registers it again.
    pub fn replace(&mut self, spec: RendererSpec) {
        self.failures.remove(&spec.id);
        self.renderers.insert(spec.id.clone(), spec);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Disable a renderer.
    pub fn disable(&mut self, id: &str) {
        if self.renderers.contains_key(id) && self.disabled.insert(id.to_string()) {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Clear all renderers.
    pub fn clear(&mut self) {
        self.renderers.clear();
        self.disabled.clear();
        self.failures.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Get a renderer by ID.
    pub fn get(&self, id: &str) -> Option<&RendererSpec> {
        self.renderers.get(id)
    }

    /// Record a renderer failure.
    pub fn record_failure(&mut self, id: &str, error: String) {
        let was_disabled = self.is_disabled(id);
        self.failures
            .entry(id.to_string())
            .or_default()
            .record_failure(error);
        if !was_disabled && self.is_disabled(id) {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Record a renderer success.
    pub fn record_success(&mut self, id: &str) {
        if let Some(state) = self.failures.get_mut(id) {
            state.record_success();
        }
    }

    /// Check if a renderer is disabled due to repeated failures.
    pub fn is_disabled(&self, id: &str) -> bool {
        self.disabled.contains(id)
            || self
                .failures
                .get(id)
                .map(|s| s.disabled_for_this_build)
                .unwrap_or(false)
    }

    /// Get failure state for a renderer.
    pub fn failure_state(&self, id: &str) -> Option<&RendererFailureState> {
        self.failures.get(id)
    }

    /// Iterate all renderers.
    pub fn renderers(&self) -> impl Iterator<Item = &RendererSpec> {
        self.renderers.values()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disable_survives_a_plugin_registering_the_renderer_again() {
        let mut registry = RendererRegistry::default();
        registry
            .register(make_renderer(
                "content.team_message",
                BuiltinRenderer::TeamMessage,
            ))
            .unwrap();
        registry.disable("content.team_message");
        registry.replace(make_renderer(
            "content.team_message",
            BuiltinRenderer::TeamMessage,
        ));
        assert!(registry.is_disabled("content.team_message"));
    }

    fn make_renderer(id: &str, builtin: BuiltinRenderer) -> RendererSpec {
        RendererSpec {
            id: id.to_string(),
            label: id.to_string(),
            callback_id: None,
            builtin,
            source: "test".to_string(),
            enabled: true,
        }
    }

    #[test]
    fn presentation_generation_changes_only_when_registry_output_can_change() {
        let mut reg = RendererRegistry::default();
        assert_eq!(reg.generation(), 0);
        let spec = make_renderer("content.text", BuiltinRenderer::TranscriptText);
        reg.register(spec.clone()).unwrap();
        assert_eq!(reg.generation(), 1);
        assert!(reg.register(spec.clone()).is_err());
        reg.disable("missing");
        assert_eq!(reg.generation(), 1);
        reg.disable("content.text");
        assert_eq!(reg.generation(), 2);
        reg.disable("content.text");
        assert_eq!(reg.generation(), 2);
        reg.replace(spec.clone());
        assert_eq!(reg.generation(), 3);
        reg.clear();
        assert_eq!(reg.generation(), 4);
        reg.register(spec).unwrap();
        assert_eq!(reg.generation(), 5);
        for _ in 0..3 {
            reg.record_failure("content.text", "failed".into());
        }
        assert_eq!(reg.generation(), 6);
        reg.record_failure("content.text", "still failed".into());
        assert_eq!(reg.generation(), 6);
        reg.clear();
        assert_eq!(reg.generation(), 7);
    }

    #[test]
    fn register_and_lookup() {
        let mut reg = RendererRegistry::default();
        reg.register(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ))
        .unwrap();
        assert!(reg.get("content.text").is_some());
    }

    #[test]
    fn duplicate_fails() {
        let mut reg = RendererRegistry::default();
        reg.register(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ))
        .unwrap();
        let err = reg
            .register(make_renderer(
                "content.text",
                BuiltinRenderer::TranscriptText,
            ))
            .unwrap_err();
        assert!(matches!(err, RendererError::DuplicateId { .. }));
    }

    #[test]
    fn renderer_disabled_after_repeated_failures() {
        let mut reg = RendererRegistry::default();
        reg.register(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ))
        .unwrap();

        reg.record_failure("content.text", "err1".into());
        reg.record_failure("content.text", "err2".into());
        assert!(!reg.is_disabled("content.text"));

        reg.record_failure("content.text", "err3".into());
        assert!(reg.is_disabled("content.text"));

        let state = reg.failure_state("content.text").unwrap();
        assert_eq!(state.consecutive_failures, 3);
        assert!(state.disabled_for_this_build);
    }

    #[test]
    fn success_resets_failure_count() {
        let mut reg = RendererRegistry::default();
        reg.register(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ))
        .unwrap();

        reg.record_failure("content.text", "err1".into());
        reg.record_failure("content.text", "err2".into());
        reg.record_success("content.text");

        let state = reg.failure_state("content.text").unwrap();
        assert_eq!(state.consecutive_failures, 0);
        assert!(!state.disabled_for_this_build);
    }

    #[test]
    fn replace_clears_failure_state() {
        let mut reg = RendererRegistry::default();
        reg.register(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ))
        .unwrap();

        reg.record_failure("content.text", "err1".into());
        reg.record_failure("content.text", "err2".into());
        reg.record_failure("content.text", "err3".into());
        assert!(reg.is_disabled("content.text"));

        reg.replace(make_renderer(
            "content.text",
            BuiltinRenderer::TranscriptText,
        ));
        assert!(!reg.is_disabled("content.text"));
    }
}
