//! The runtime and the in-tree plugins as tables of text, embedded.
//!
//! `build.rs` walks `runtime/` and `plugins/` and writes the tables: one
//! entry per file, the path `runtime/<name>/...` or `plugins/<name>/...`,
//! and the file's text. Std only, so every binary that hosts the runtime
//! (`rustbucket`, `rb-harness`) embeds the same files without linking the
//! other.

/// Every file of every runtime component and bundled plugin, as
/// `runtime/<name>/<path>` or `plugins/<name>/<path>`.
pub static FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/bundle.rs"));

/// The runtime's documentation, `runtime/doc/<name>.md`, which `rustbucket
/// doc` prints.
pub static DOCS: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/docs.rs"));
