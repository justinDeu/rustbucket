//! Shared string constants for the permissions subsystem.
//!
//! Centralizing these keeps the Lua-facing spellings (effect names, tool and
//! parameter identifiers) and the lock-poison error text consistent across the
//! registry, engine, and Lua bindings.

/// Error message prefix used when a registry mutex is found poisoned.
pub const REGISTRY_LOCK_POISONED: &str = "registry lock poisoned";

/// Canonical lowercase spelling of the `allow` permission effect.
pub const EFFECT_ALLOW: &str = "allow";
/// Canonical lowercase spelling of the `ask` permission effect.
pub const EFFECT_ASK: &str = "ask";
/// Canonical lowercase spelling of the `deny` permission effect.
pub const EFFECT_DENY: &str = "deny";
/// Canonical lowercase spelling of the `pass` permission effect.
pub const EFFECT_PASS: &str = "pass";

/// Parameter / matcher field carrying a shell command.
pub const FIELD_COMMAND: &str = "command";
