//! What the engine's queries return when one value type does not say it
//! all. The daemon turns each into its `ServerEvent`.

use rb_ipc::{ModelDetail, ModelListSource, PermissionModeInfo, ProviderInfo, WorkspaceRootInfo};
use std::collections::BTreeMap;

/// Every provider the engine knows, and the one a session talks to.
#[derive(Clone, Debug)]
pub struct ProviderListing {
    pub providers: Vec<ProviderInfo>,
    pub current: String,
}

/// The models of one provider, or of every registered provider with
/// `provider` set to `"all"` and each model qualified by its provider.
#[derive(Clone, Debug)]
pub struct ModelListing {
    pub provider: String,
    pub models: Vec<String>,
    /// The session's model, bare, when the list covers its provider.
    pub current: String,
    pub source: ModelListSource,
    /// The context window of `current`.
    pub context_window: Option<u32>,
    /// What the catalog knows of each model, keyed as `models` names it.
    pub details: BTreeMap<String, ModelDetail>,
}

/// A session's permission modes and the one it is in.
#[derive(Clone, Debug)]
pub struct ModeListing {
    pub modes: Vec<PermissionModeInfo>,
    pub current: String,
}

/// Whether a session is in memory, whether a client owns its input, and
/// whether it has work that closing or reopening it would lose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionActivity {
    pub live: bool,
    pub held: bool,
    pub busy: bool,
    /// The clients and holds that keep it open.
    pub clients: u32,
    /// A turn runs in it.
    pub turn: bool,
    /// What runs for it besides the turn.
    pub work: rb_ipc::SessionWork,
}

/// A session's workspace directories, with the text `/add-dir` shows.
#[derive(Clone, Debug)]
pub struct RootsListing {
    pub roots: Vec<WorkspaceRootInfo>,
    pub notice: String,
}

/// A writer attached to a session's stream with [`crate::Engine::subscribe`].
#[derive(Debug)]
pub struct Subscription {
    pub handle: crate::bus::AttachHandle,
    /// The events after the writer's `from_seq` went to it first.
    pub replayed: bool,
    /// The newest part of the session's transcript, when they did not.
    /// Empty when they did.
    pub transcript: crate::TranscriptTail,
    /// The `seq` of the last event of the stream when the writer attached.
    pub last_seq: u64,
}
