//! What protocol 2 puts on a line: the handshake, requests with ids, and
//! the kinds of message the daemon sends.
//!
//! A client opens with [`Hello`]. The daemon answers with [`Welcome`], or
//! with a [`ServerMessage::Push`] of an `Error` and a closed socket when it
//! does not speak the client's protocol. After that every request carries
//! an id, and the daemon answers each with exactly one
//! [`ServerMessage::Reply`] holding the events that answer it. A session's
//! stream comes as a [`ServerMessage::Stream`] header, then
//! [`ServerMessage::Event`]s. Anything else the daemon tells a client on its
//! own is a [`ServerMessage::Push`].

use crate::stream::{SessionEvent, StreamHeader};
use crate::{ClientRequest, ServerEvent};
use rb_schema::plugin::PluginInfo;
use serde::{Deserialize, Serialize};

/// What kind of program a connection is. A session counts the interactive
/// kinds as its clients and reports the kind that opened it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// The terminal UI.
    Tui,
    /// A run with no person at the other end: `rustbucket run`.
    Headless,
    /// Any other client. A script or a bridge that attaches has someone
    /// watching, as far as the daemon can tell.
    #[default]
    Client,
}

impl ClientKind {
    /// Whether a person may be at this client: it counts in a session's
    /// `clients`.
    pub fn is_interactive(self) -> bool {
        !matches!(self, Self::Headless)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl From<ClientKind> for rb_schema::session::SessionOrigin {
    fn from(kind: ClientKind) -> Self {
        match kind {
            ClientKind::Tui => Self::Tui,
            ClientKind::Headless => Self::Headless,
            ClientKind::Client => Self::Client,
        }
    }
}

/// The first line a client sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The client's [`crate::PROTOCOL_VERSION`].
    pub protocol: u32,
    /// What the client is, for the daemon's log.
    pub client: String,
    /// What kind of program it is. Absent from clients that predate it,
    /// which are taken for [`ClientKind::Client`].
    #[serde(default, skip_serializing_if = "ClientKind::is_default")]
    pub client_kind: ClientKind,
    /// An id the client makes once per process and sends on every
    /// reconnect. The daemon uses it to tell that a client that comes back
    /// after a handoff is the one that owned a session's input before it.
    /// Absent from clients that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

/// The daemon's answer to [`Hello`]: its build, and what a new session needs
/// before it opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol: u32,
    /// The daemon's build.
    pub version: String,
    /// The provider and model a session gets when the client names none.
    #[serde(default)]
    pub default_provider: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    /// The provider the daemon's config and `init.lua` asked for at boot,
    /// whether or not it is registered. `default_provider` is empty when it
    /// is not, and a client names this one in its error.
    #[serde(default)]
    pub requested_provider: Option<String>,
    /// Whether `openai-chatgpt`, the provider that signs in through a
    /// browser, has no stored sign-in. A client that opens a session on it
    /// asks for `ProviderLogin` first.
    #[serde(default)]
    pub login_required: Option<bool>,
    /// The plugins every client gets: bundled, installed and user plugins,
    /// which do not depend on a session (plugins 2.3). The enabled ones come
    /// first, in the order they load. Absent from older daemons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugins: Option<Vec<PluginInfo>>,
}

/// One line a client sends.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello(Hello),
    Request { id: u64, request: ClientRequest },
}

/// One line the daemon sends.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome(Welcome),
    /// Everything that answers request `id`, in order. A request whose work
    /// goes on after it was accepted (a turn, a sign-in) is answered when it
    /// is accepted, and its work reports on the session's stream or in
    /// pushes.
    Reply {
        id: u64,
        events: Vec<ServerEvent>,
    },
    /// An event of a session's stream, in its short form (see
    /// [`crate::stream::wire`]). A [`crate::stream::Resolver`] fed the
    /// stream's header makes it whole.
    #[serde(
        serialize_with = "crate::stream::wire::serialize",
        deserialize_with = "crate::stream::wire::deserialize"
    )]
    Event(SessionEvent),
    /// What the events of one session's stream share, sent when the
    /// connection attaches to it and before any of them.
    Stream(StreamHeader),
    /// Something the daemon tells a client outside any reply and any
    /// session's stream: a background job's state, a sign-in's progress.
    Push {
        event: ServerEvent,
    },
}

impl ServerMessage {
    /// The protocol 1 events this message stands for: a reply's events, a
    /// push, or what a stream event replaces (see
    /// `SessionEvent::to_server_events`). Nothing for a `Welcome`.
    pub fn to_server_events(&self) -> Vec<ServerEvent> {
        match self {
            Self::Welcome(_) | Self::Stream(_) => Vec::new(),
            Self::Reply { events, .. } => events.clone(),
            Self::Event(event) => event.to_server_events(),
            Self::Push { event } => vec![event.clone()],
        }
    }
}
