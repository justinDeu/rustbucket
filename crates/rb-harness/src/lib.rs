//! `rb-harness`: a test harness for the TUI, never shipped or installed.
//!
//! One process hosts the daemon's engine, the TUI linked to it over a
//! socket pair (the normal protocol, no socket file), and the `fake`
//! provider scripted through a direct handle, so cards, approvals, retries
//! and auto-review verdicts come from the real engine. The process lives in
//! its own user, mount and pid namespaces with a private, capped tmpfs over
//! `/tmp` (`ns`): its files vanish when it exits. Verbs come from any shell
//! over its control socket (`socket`), the one file the host sees.

pub mod cli;
pub mod host;
pub mod ns;
pub mod socket;
pub mod terminal;
