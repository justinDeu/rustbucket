//! The terminal client: input, layout, rendering and the UI's Lua host. It
//! talks to the daemon and holds no behavior of its own.

pub use rb_diagrams::worker as diagram_worker;
pub mod actions;
pub mod claims;
pub mod clipboard;
mod color_names;
pub mod commands;
pub mod diagnostics;
pub mod dictation;
pub mod events;
pub mod highlight;
pub mod hyperlink;
pub mod input_layout;
pub mod keymap;
pub mod layout;
pub mod live_output;
pub mod lua;
pub mod markdown;
pub mod mention;
pub mod panels;
mod recap;
pub mod recovery;
pub mod render_tree;
pub mod renderer;
pub mod runtime;
pub mod state;
pub mod surface;
pub mod terminal;
pub mod text;
pub mod theme;
pub mod turns_ui;
pub mod viewport;
pub mod win_geometry;

use anyhow::Result;
use rb_client::link::DaemonLink;
use std::path::PathBuf;

/// Run the terminal UI over `link`, opening (or resuming) a session.
pub async fn run(link: impl DaemonLink + 'static, args: runtime::TuiStartArgs) -> Result<()> {
    runtime::TuiRuntime::start(args, Box::new(link)).await
}

/// Run the terminal UI over `link`, attached to the live session
/// `session_id`.
pub async fn run_attach(
    link: impl DaemonLink + 'static,
    session_id: String,
    from_seq: Option<u64>,
    config_dir: PathBuf,
    build_id: String,
    bundle: lua::Bundle,
) -> Result<()> {
    runtime::TuiRuntime::start_attach(
        Box::new(link),
        session_id,
        from_seq,
        config_dir,
        build_id,
        bundle,
    )
    .await
}

/// Preview UI files locally, without connecting to or starting a daemon.
/// `None` supplies a demonstration transcript; an empty vector stays empty.
/// Only navigation, resize and quit are accepted; Lua effects are not executed.
pub async fn run_preview(
    config_dir: PathBuf,
    bundle: lua::Bundle,
    transcript: Option<Vec<rb_schema::transcript::TranscriptMessage>>,
) -> Result<()> {
    runtime::preview::run(config_dir, bundle, transcript).await
}

#[cfg(test)]
mod compaction_tests;
