//! The inject settings, which `rb.opt.inject` patches: the limits of the
//! injection seam and who may wake a session. The queue itself is the
//! host's.

pub use rb_agent::inject::InjectSettings;

/// Wakes a session may take in an hour unless the config says otherwise.
pub const DEFAULT_MAX_WAKES_PER_HOUR: u32 = 60;

/// The inject settings of a session:
///
/// ```lua
/// rb.opt.inject = { max_note_chars = 4000, max_call_chars = 16000,
///   max_wakes_per_hour = 60, wake_clients = { "ci-bridge" } }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InjectConfig {
    pub settings: InjectSettings,
    /// Clients, by the name they give in `Hello`, that may wake a session
    /// they do not own. A client names itself (`rustbucket send --as`), so any
    /// local process can claim a listed name: the list guards against
    /// accidents, it does not authenticate.
    pub wake_clients: Vec<String>,
    pub max_wakes_per_hour: u32,
}

impl Default for InjectConfig {
    fn default() -> Self {
        Self {
            settings: InjectSettings::default(),
            wake_clients: Vec::new(),
            max_wakes_per_hour: DEFAULT_MAX_WAKES_PER_HOUR,
        }
    }
}
