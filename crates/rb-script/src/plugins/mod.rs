//! The plugin model (plugins 1 to 4 and 9.1): manifests, the places plugins
//! live, resolution into the set that loads, and the declarative components
//! a host with no Lua still gets.
//!
//! [`resolve`] is pure Rust. It reads plugin directories and the config
//! layers it is given and decides which plugins are enabled, in which order
//! they load, which grants and claims stand, and what went wrong. Running a
//! plugin's Lua belongs to the script hosts.
//!
//! The Lua module roots of a resolved set come from
//! [`ResolvedSet::module_roots`], which hands the plugins to `rb_lua`'s
//! runtime path in priority order.

pub mod components;
pub mod discover;
mod manifest;
pub mod options;
pub mod payloads;
pub mod prompt_files;
mod resolve;
pub mod roots;
mod source;
pub mod tools_json;

pub use components::{Components, McpFile, halves, parse_hooks};
pub use manifest::{
    DEFAULT_SECTION_BYTES, Grants, MAX_SECTION_BYTES, Manifest, valid_name_part, valid_plugin_name,
};
pub use options::{OptionSpec, OptionType};
pub use prompt_files::replacement_hashes;
pub use rb_lua::PluginRoot;
pub use resolve::{
    ConfigLayer, EnableEntry, EnableLayer, GrantApproval, ResolveInputs, ResolvedPlugin,
    ResolvedSet, resolve,
};
pub use roots::{
    ProjectCode, ProjectInit, TrustState, WorkspaceTrust, project_code_globs, snapshot_tree_hash,
};
pub use source::{Candidate, bundled, scan, tree_hash};
