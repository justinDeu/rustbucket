//! The daemon end of a protocol 2 connection, for tests of clients. Other
//! crates' tests use it, so it is always compiled.

use rb_ipc::stream::{SessionEvent, StreamHeader, Wire};
use rb_ipc::{
    ClientMessage, ClientRequest, ServerEvent, ServerMessage, Welcome, decode_line, encode_line,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};

/// One accepted connection, past the handshake.
pub struct FakeConn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
    /// The `sid` each session's stream got when its first event went out.
    streams: std::collections::HashMap<String, u32>,
}

impl FakeConn {
    /// Accept the next connection on `listener` and welcome it as a daemon
    /// of build `version`.
    pub async fn accept(listener: &UnixListener, version: &str) -> Self {
        let (stream, _) = listener.accept().await.expect("accept");
        Self::welcome(stream, version).await
    }

    /// Read the client's hello on `stream` and answer with a welcome.
    pub async fn welcome(stream: UnixStream, version: &str) -> Self {
        let (read, write) = stream.into_split();
        let mut conn = Self {
            lines: BufReader::new(read).lines(),
            write,
            streams: Default::default(),
        };
        let hello = conn.lines.next_line().await.expect("read hello");
        let hello = hello.expect("the client said hello");
        assert!(
            matches!(decode_line(&hello), Ok(ClientMessage::Hello(_))),
            "the client opens with hello: {hello}"
        );
        conn.send(&ServerMessage::Welcome(Welcome {
            protocol: rb_ipc::PROTOCOL_VERSION,
            version: version.to_string(),
            default_provider: None,
            default_model: None,
            requested_provider: None,
            login_required: None,
            plugins: None,
        }))
        .await;
        conn
    }

    /// The next request and its id, or `None` once the client hung up.
    pub async fn next_request(&mut self) -> Option<(u64, ClientRequest)> {
        loop {
            let line = self.lines.next_line().await.ok()??;
            if let Ok(ClientMessage::Request { id, request }) = decode_line(&line) {
                return Some((id, request));
            }
        }
    }

    pub async fn send(&mut self, message: &ServerMessage) {
        let line = encode_line(message).expect("encode");
        let _ = self.write.write_all(line.as_bytes()).await;
    }

    pub async fn reply(&mut self, id: u64, events: Vec<ServerEvent>) {
        self.send(&ServerMessage::Reply { id, events }).await;
    }

    pub async fn push(&mut self, event: ServerEvent) {
        self.send(&ServerMessage::Push { event }).await;
    }

    /// Send `event` on its session's stream, as a daemon does: the first
    /// event of a session goes after the stream's header, and every event
    /// names its turn.
    pub async fn event(&mut self, mut event: SessionEvent) {
        let next = self.streams.len() as u32 + 1;
        let sid = match self.streams.get(&event.session_id) {
            Some(sid) => *sid,
            None => {
                self.streams.insert(event.session_id.clone(), next);
                self.send(&ServerMessage::Stream(StreamHeader {
                    sid: next,
                    v: event.v,
                    session_id: event.session_id.clone(),
                    parent_tool_use_id: event.parent_tool_use_id.clone(),
                    turn_id: None,
                }))
                .await;
                next
            }
        };
        event.wire = Wire {
            sid,
            same_turn: false,
        };
        self.send(&ServerMessage::Event(event)).await;
    }
}
