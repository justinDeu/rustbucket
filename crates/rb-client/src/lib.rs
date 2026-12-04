//! Drive a daemon from another process: find or start it, connect, say
//! hello, send requests and read their replies and the sessions' streams.
//! The crate starts the program the caller names and prints nothing.

pub mod client;
pub mod daemon;
pub mod link;
pub mod reconnect;
#[doc(hidden)]
pub mod testing;
pub mod view;
