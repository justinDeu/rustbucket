//! The Unix socket server over the engine: accept loop, connections, request
//! handling, the pid file. It calls nothing in `rb-client`.
//!
//! The modules take the crate's names with `use crate::*`: the shared
//! `use` lines below and each module's items.

use anyhow::{Result, anyhow};
use rb_engine::SharedApp;
use rb_engine::config::AppConfig;
use rb_engine::turns::{TurnRunner, TurnWork};
use rb_ipc::{ClientMessage, ClientRequest, ServerEvent, ServerMessage, decode_line, encode_line};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Map from session_id to the cooperative cancellation token for its
/// in-flight turn. Lifted onto `Engine` (issue #94) and sourced from
/// [`Engine::active_turns`] so the daemon's client-turn paths and the
/// monitor wake path share one serialization point — a monitor may only
/// inject a continuation when a session's slot is free. `CancelTurn`
/// semantics are unchanged: setting the flag asks the agent loop to stop at
/// the next safe checkpoint.
use rb_engine::ActiveTurns;

mod attach;
mod connection;
pub mod control;
mod dispatch;
mod handlers;
pub mod handoff;
mod lanes;
mod outbox;
mod pid_watch;
mod replies;
pub mod runtime_lease;
mod server;

pub use control::server::SwapProcesses;
pub use server::run as serve;

use attach::*;
use connection::*;
use dispatch::*;
use handlers::*;
use lanes::*;
