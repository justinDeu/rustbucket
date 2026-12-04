//! Input the user sends to a session while it works: when it reaches the
//! model, what the daemon answers with, and the queue it keeps.

use rb_schema::transcript::ImageRef;
use serde::{Deserialize, Serialize};

/// Child steering receipts distinguish durable admission from transcript delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSteerStatus {
    Accepted,
    Pending,
    Delivered,
    Cancelled,
}

/// When a message sent with `SubmitInput` reaches the model.
///
/// An idle session starts a turn with the message whatever it says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Join the running turn: the message goes out as the user's own with
    /// the next request, after the tool calls that run now have their
    /// results.
    #[default]
    Steer,
    /// Wait for the turn to end. One queued message starts each turn, in the
    /// order they were admitted.
    Queue,
    /// Stop the turn now, as `CancelTurn` does, and start the next one with
    /// the message.
    Interrupt,
}

/// What became of a message `SubmitInput` carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admission {
    /// The session was idle: a turn started with the message.
    Started,
    /// The message waits in the session's queue.
    Pending,
    /// A message with this `client_msg_id` was admitted before. Nothing
    /// changed, and the event carries the first admission's `seq`.
    Duplicate,
}

/// A message that waits for its turn, as the daemon lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInput {
    /// The id the sender gave the message.
    pub client_msg_id: String,
    /// The message's place in the session's admission order. Starts at 1 and
    /// never repeats, across daemon restarts.
    pub seq: u64,
    pub delivery: Delivery,
    /// What was typed. File mentions are left out, as in a transcript's
    /// prompt text.
    pub text: String,
    /// The pictures it attaches, to send again as `ImageInput::Stored` when
    /// a client takes the message back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// The client that sent it, by the name it gave in `Hello`.
    pub from: String,
}
