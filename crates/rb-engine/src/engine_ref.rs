//! A weak handle to the engine, for state the engine itself owns.
//!
//! A `Weak<Engine>` (or `Arc<Engine>`) stored inside a type that `Engine`
//! owns makes `Engine` contain itself. Proving `Engine: Send` or
//! `Engine: Sync` then goes through a cycle, and rustc does not cache trait
//! results inside a cycle. When the type sits on the path every future
//! takes, each future's `Send` proof walks the whole engine again.
//!
//! Measured on 2026-11-05 with a `Weak<Engine>` in `handoff::Lifecycle`,
//! which every admitted operation holds across its awaits:
//! `cargo check -p rb-engine` went from 16 s to 57 s, a cold debug build of
//! rb-engine from 45 s to 138 s, and adding one field to `Lifecycle` from a
//! 33 s rebuild to 123 s. The same field as a [`WeakEngine`] cost nothing.
//!
//! A trait object declares its auto traits, so the walk stops at this
//! handle. Anything the engine owns that needs the engine back holds a
//! [`WeakEngine`], never a `Weak<Engine>`. Values the engine keeps behind a
//! trait object already (`Arc<dyn Tool>`, boxed callbacks) are fine. A test
//! below rejects `Weak<Engine>` in this crate's sources.

use crate::Engine;
use std::any::Any;
use std::sync::{Arc, Weak};

#[derive(Clone)]
pub(crate) struct WeakEngine(Weak<dyn Any + Send + Sync>);

impl WeakEngine {
    pub(crate) fn new(engine: &Arc<Engine>) -> Self {
        let weak: Weak<dyn Any + Send + Sync> = Arc::<Engine>::downgrade(engine);
        Self(weak)
    }

    pub(crate) fn upgrade(&self) -> Option<Arc<Engine>> {
        let engine = self.0.upgrade()?;
        Some(
            engine
                .downcast::<Engine>()
                .unwrap_or_else(|_| unreachable!("a WeakEngine holds an Engine")),
        )
    }
}

/// A handle that never upgrades.
impl Default for WeakEngine {
    fn default() -> Self {
        let weak: Weak<dyn Any + Send + Sync> = Weak::<Engine>::new();
        Self(weak)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_handle_never_upgrades() {
        assert!(WeakEngine::default().upgrade().is_none());
    }

    /// See the module docs: a `Weak<Engine>` inside the engine slows every
    /// build of this crate by minutes.
    #[test]
    fn no_source_holds_a_plain_weak_engine() {
        fn walk(dir: &std::path::Path, hits: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).expect("read src") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    walk(&path, hits);
                } else if path.extension().is_some_and(|e| e == "rs")
                    && path.file_name().is_some_and(|n| n != "engine_ref.rs")
                {
                    let text = std::fs::read_to_string(&path).expect("read source");
                    for (n, line) in text.lines().enumerate() {
                        let line = line.replace(' ', "");
                        if ["Weak<Engine>", "Weak<crate::Engine>", "Weak<core::Engine>"]
                            .iter()
                            .any(|pattern| line.contains(pattern))
                        {
                            hits.push(format!("{}:{}", path.display(), n + 1));
                        }
                    }
                }
            }
        }
        let mut hits = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut hits,
        );
        assert!(
            hits.is_empty(),
            "hold the engine as crate::engine_ref::WeakEngine: {hits:?}"
        );
    }
}
