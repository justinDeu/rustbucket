//! The daemon's brain as a library: sessions, the turn lifecycle,
//! approvals, the provider hub, spawns, monitors, teams, and the daemon-side
//! Lua host.
//!
//! `Engine` is defined in `core.rs`. The other files add `impl Engine`
//! blocks by subject. A subsystem keeps its state behind private fields in a
//! module of its own (`providers`, `sessions`, `settings`), and `Engine`
//! holds it as one field. Older files take the crate's names with
//! `use crate::*`. A file that changes names its imports instead.

use self::bus::SessionBus;
use crate::config::providers::ProviderConfig;
use crate::script::LuaHost;
use anyhow::{Result, anyhow};
use rb_agent::agents::SpawnRequest;
use rb_agent::executor::record_tool_outcome;
use rb_agent::hooks::{HookBus, Hooks};
use rb_agent::session::SessionRecord;
use rb_agent::session::transcript::open_tool_calls;
use rb_agent::turn::EventSink;
use rb_agent::turn::{AskCall, AskPolicy, TurnInput, TurnLimits, TurnMeta, TurnOutcome};
use rb_agent::turn::{EditedInput, check_edit};
use rb_ipc::{
    AgentInfo, ApprovalDecision, ApprovalScope, GrantBreadth, PipelineInfo, PipelineNodeInfo,
    RunInfo, ServerEvent,
};
use rb_schema::hook::{
    AgentFinishCtx, ApprovalResolvedCtx, ApprovalResolvedItem, ModeChangedCtx, ModelChangedCtx,
    PromptSubmitCtx, PromptSubmitResult, RootsChangedCtx, SessionEndCtx, SessionStartCtx, SpawnCtx,
    SpawnVerdict, TurnEndCtx, TurnOrigin,
};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};
use rb_tools::Tool;
use rb_tools::exec::Exec;
use rb_tools::permissions::AllowSource;
use rb_tools::permissions::PermissionEngine;
use rb_tools::permissions::PermissionRule;
use rb_tools::permissions::ToolName;
use rb_tools::scope::ScopeNeed;
use rb_tools::{ToolRegistry, ToolSet, ToolState};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

// The scripting layer, a crate of its own below this one. Its modules keep
// their paths here so the engine names them as it always did.
pub use rb_script::{commands, config, export, hooks, plugins, safe_read, script};

mod approvals;
mod ask;
mod attention;
pub mod bus;
mod catalog;
mod command_run;
pub use command_run::CommandEnd;
pub mod child_steering;
mod compaction;
mod config_reload;
mod core;
mod daemon_events;
pub mod development;
mod engine_ref;
mod for_tests;
mod handoff;
mod handoff_continuation;
mod handoff_owners;
mod history;
pub use handoff::{
    AdmissionError, HandoffBlocker, HandoffRefusal, Operation, SelfdevRequest, SwapHost,
};
pub use handoff_continuation::ParkedOutcome;
/// How long a client that lost its link has to claim its sessions back:
/// the input owner across a handoff, and the last holder of a session whose
/// link the daemon cut.
pub use handoff_owners::RESERVATION as RECLAIM_WINDOW;
pub mod health;
mod images;
pub mod inject;
mod jobs;
mod live;
mod mcp;
pub(crate) mod modes;
mod plugin_calls;
mod plugin_channel;
mod plugin_questions;
mod plugin_set;
mod prompt;
mod provider_ops;
mod provider_status;
mod providers;
mod queries;
mod questions;
mod refine;
mod refusal;
pub use refusal::Refusal;
mod registry;
mod selfdev;
mod session_api;
mod session_hooks;
mod session_ops;
mod session_runtime;
mod sessions;
mod settings;
mod small_model;
mod snapshots;
mod spawn;
#[doc(hidden)]
pub mod spec_fixtures;
pub mod status;
pub mod teams;
pub mod test_api;
// The test helpers are one source file that `rb-engine-testing` also builds,
// against the public API. `extern crate self` makes its `rb_engine::` paths
// name this crate here.
#[cfg(test)]
extern crate self as rb_engine;
#[cfg(test)]
#[path = "../../rb-engine-testing/src/lib.rs"]
pub(crate) mod testing;
#[cfg(test)]
pub(crate) mod tests;
mod tools;
pub mod turns;
mod vm_watch;
mod workspace;

// The types the turn loop shares with the daemon live in `rb_agent::host`.
pub use rb_agent::host::{PendingApproval, PendingApprovals, ProviderHandle, SessionHandle};
// A call held with an approval batch, as the daemon passes it back.
pub use rb_agent::session::index::SessionFilter;
pub use rb_agent::turn::HeldCall;

pub use self::core::{Engine, EngineBuilder};
pub use jobs::{Monitor, MonitorCall, MonitorConfig, MonitorPredicate};
pub use mcp::host::{EngineToolHost, ServedCall, ServedEnd};
pub use plugin_set::{RunAuthority, SessionPlugins, assess_workspace};
pub use queries::{
    ModeListing, ModelListing, ProviderListing, RootsListing, SessionActivity, Subscription,
};
pub use session_ops::OpenOptions;
pub use session_ops::Release;
pub use session_ops::transcript::TranscriptTail;
pub use session_runtime::{ConfigError, SessionRuntime};
pub use spawn::{
    AppliedChanges, ChildOutcome, ChildRun, EndedRun, RunOutcome, RunView, SpawnBackend,
    SpawnService,
};

pub(crate) use registry::TeamRuntime;
pub(crate) use tools::build_tool_registry;
pub(crate) use turns::{ContextFor, QueueItem, TurnContext, TurnRunner, TurnWork};

/// Map from session id to the cooperative cancel token of its in-flight turn.
/// Lifted out of `daemon::server` onto `Engine` (issue #94) so the daemon's
/// client-turn paths and the monitor wake path share one serialization point:
/// a monitor may only inject a continuation when this slot is free, and the
/// turn-completion path drains queued wakes. `CancelTurn` semantics are
/// unchanged — the daemon still reads the token out of this map.
pub type ActiveTurns = Arc<Mutex<HashMap<String, CancellationToken>>>;

/// Daemon-shared handle. Cheaply cloneable; Engine uses interior
/// mutability so callers do not need to lock the whole struct just to
/// look up a session.
pub type SharedApp = Arc<Engine>;
