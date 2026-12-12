//! The Lua kit both script hosts stand on (architecture 4.5, plugins A10, A12).
//!
//! The daemon's host (`rb_engine::script`) and the UI's (`rb_tui::lua`) each
//! wrote their own deadline hook, JSON converters, callback table,
//! `package.path` helper and `ensure_rb_table`. This crate holds the one copy
//! and the parts of the plugin system that sit below both hosts:
//!
//! - [`actor`]: the thread a VM's callbacks run on, as coroutines that may
//!   wait, with their sessions, scopes and the watchdog.
//! - [`Vm`]: a VM with the runtime path in place of `package.path` and the
//!   string metatable locked.
//! - [`deadline`]: the instruction-count deadline, installed once per VM on
//!   every thread with `Lua::set_global_hook`.
//! - [`json`]: the one Lua and JSON bridge, with `null` handling pinned.
//! - [`CallbackTable`]: Lua functions held by Rust under string ids.
//! - [`runtime_path`]: module roots and `require`.
//! - [`plugins`]: the module roots of a resolved plugin set, in priority order.
//! - [`env`]: plugin, user and project environments, with the reduced library,
//!   per-environment `require`, `load` and `coroutine`, and a read-only `rb`
//!   view.
//! - [`plugin_api`]: what `rb.plugin.setup` registers for the host to run.
//! - [`plugin_spec`]: `rb.plugins.setup`, the lazy.nvim-style spec, and the
//!   merge of its fragments.
//! - [`attribution`]: the owner of a call, from the root the host started and
//!   the chunk that called.
//! - [`doc`]: API descriptors.
//! - [`base`]: `rb.api_level`, `rb.has`, `rb.log`, `rb.json`, `rb.rtp`,
//!   `rb.plugin`.
//! - [`spec`]: the runner of the plugin specs, which the hosts' `rb.test`
//!   APIs stand on.

pub use mlua;

pub mod actor;
pub mod attribution;
pub mod base;
pub mod callbacks;
pub mod config;
pub mod config_extensions;
pub mod config_mcp;
pub mod config_models;
pub mod config_prompt;
pub mod config_runtime;
pub mod config_session;
pub mod config_tools;
pub mod config_ui;
pub mod deadline;
pub mod diag;
pub mod doc;
pub mod env;
pub mod inert;
pub mod json;
pub mod lazy;
pub mod opt_value;
pub mod options;
pub mod plugin_api;
pub mod plugin_options;
pub mod plugin_spec;
pub mod plugins;
pub mod runtime_path;
pub mod settings;
mod shared;
pub mod spec;
pub mod types;
mod vm;

pub use attribution::{Attribution, Owner, Root};
pub use callbacks::{CallbackId, CallbackTable};
pub use env::{Env, EnvSpec, Library, plain_message};
pub use plugins::{PluginModules, Rank};
pub use runtime_path::{ModuleRoot, PluginRoot, set_runtime_path};
pub use vm::{
    Budgets, LoadError, LoadGuard, RegistrationWindow, StdlibSet, Vm, VmOptions, rb_table,
};

/// The level of the `rb` API this crate's bindings implement.
pub const API_LEVEL: u32 = 1;
