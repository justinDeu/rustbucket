//! What a rewind or a fork waits on: the prompt to put back and whether the
//! copy should open. The pickers that start them are Lua (`rb.ui.picker`);
//! the daemon's list of turns is `snapshot.history`.

/// What waits on the daemon's answer to a rewind or a fork.
#[derive(Clone, Debug, Default)]
pub struct TurnsUi {
    /// The prompt of the turn a rewind was asked for. It goes back in the
    /// input box when `SessionRewound` arrives.
    pub restore_prompt: Option<String>,
    /// The pictures of that prompt, which return under its chips.
    pub restore_images: Vec<rb_schema::transcript::ImageRef>,
    /// A fork was asked for. The client opens the new session when
    /// `SessionForked` arrives, and puts `restore_prompt` in its input.
    pub awaiting_fork: bool,
    /// This client answered a plan card with the fresh-session choice, in
    /// this session. The daemon announces the handoff to every client
    /// attached to the session, and only the one that answered follows it:
    /// two that did would send the plan twice.
    pub awaiting_plan_handoff: Option<String>,
}
