//! The daemon's scripting layer: the Lua host and its `rb` API (`script/`),
//! the plugin discovery, trust and resolution (`plugins/`), the layered
//! configuration (`config/`), the command registry (`commands/`) and the
//! hook adapters (`hooks/`).
//!
//! The crate sits below rb-engine and never names the engine. What a script
//! can reach in the core comes in through the host interface, the traits and
//! declarations the host implements and binds into a VM:
//!
//! - [`script::SessionHost`] and [`script::DaemonSessions`]
//!   (`script/api/host.rs`): what `rb.session`, `rb.inject`, `rb.notify`,
//!   `rb.model`, `rb.spawn.run`, `rb.development` and `rb.sessions` ask of
//!   the daemon.
//! - [`script::api::ask::PluginQuestions`]: where `rb.ask` raises its
//!   questions.
//! - [`spawn::SpawnBackend`] and [`spawn::ChildRun`]: what runs a child
//!   agent, provided by scripts and by the host.
//! - [`hooks::HookBackend`] and `rb_agent::hooks::Hooks`: how handlers run.
//! - [`admission::Lifecycle`]: the fence every callback is admitted through.
//! - [`script::api::tools::declare_host_tools`]: the tools the host serves
//!   itself, so a script cannot take their names.
//!
//! Everything else here is mechanism a user can replace from Lua. Code that
//! needs the engine's state (sessions, approvals, providers) belongs in
//! rb-engine, which implements these traits.

pub mod admission;
pub mod commands;
pub mod config;
pub mod development;
pub mod export;
pub mod fingerprint;
pub mod hooks;
pub mod plugins;
pub mod safe_read;
pub mod script;
pub mod spawn;
#[doc(hidden)]
pub mod spec_fixtures;
#[doc(hidden)]
pub mod testing;
