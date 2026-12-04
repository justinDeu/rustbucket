//! Test support for the workspace's own tests. Dev-only: no crate lists it
//! under `[dependencies]`.
//!
//! - [`wire`]: a fake model server that speaks a real provider wire format,
//!   so the real drivers build the requests and parse the streams.
//! - [`TestDir`]: a temp directory that removes itself, under one base.
//! - [`TestRoots`]: temp config, data and working directories.
//! - [`golden`]: compare a value with a JSON file kept beside the tests.
//!
//! It names no type of another workspace crate but the sweep of the test
//! temp parents, `rb-sweep`, which is std-only and names none itself, so
//! every crate can use this one in its tests without a dependency cycle.

pub mod wire;

mod dirs;
mod golden;
mod roots;

pub use dirs::{SOCKET_PATH_LIMIT, TestDir, assert_socket_path, base_dir};
pub use golden::golden;
pub use rb_sweep::keep_requested;
pub use roots::TestRoots;

/// How long a test waits on something that should finish before it calls it
/// a hang. A backstop for a deadlock and never a measure of speed: a loaded
/// machine runs a debug build many times slower, and a test that fails when
/// the machine is busy guards nothing.
pub const HANG_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
