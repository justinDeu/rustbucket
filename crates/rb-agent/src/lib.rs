//! The agent loop: turns, `ToolExecutor`, prompt assembly, compaction, and the
//! session log and store.

pub mod agent;
pub mod agents;
pub mod auto;
pub mod backend;
pub mod context;
pub mod executor;
pub mod hooks;
pub mod host;
pub mod images;
pub mod inject;
pub mod path_scope;
pub mod prompt;
pub mod session;
#[cfg(test)]
mod test_support;
mod tool_facts;
pub mod tool_output_cap;
pub mod turn;
