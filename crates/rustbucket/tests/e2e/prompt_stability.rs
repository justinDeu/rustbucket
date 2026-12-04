//! The fixed part of every request: the system blocks and the tool list of a
//! fresh session. The prompt cache reuses a prefix only while it is byte for
//! byte the same, so that part may not change between turns, and it holds no
//! instruction block when no instruction file is in reach.

use crate::harness::{Env, Script, Wire};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The instruction-file block of `body`, when it has one.
fn instruction_block(body: &Value) -> Option<&str> {
    body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .find(|text| text.starts_with("# Instruction files"))
}

/// The directories from `root` up to the filesystem root that hold an
/// instruction file.
///
/// The files come from the directory of the session and from every directory
/// above it, so where the test's temp dir lands decides what they are.
fn dirs_with_instruction_files(root: &Path) -> Vec<PathBuf> {
    root.ancestors()
        .filter(|dir| {
            ["AGENTS.md", "CLAUDE.md"]
                .iter()
                .any(|name| dir.join(name).is_file())
        })
        .map(Path::to_path_buf)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_fixed_part_of_a_request_holds_still_within_a_session() {
    // A tool call makes a second request in the same session.
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "glob", json!({"pattern": "*"}))
            .text("ok"),
        Wire::AnthropicMessages,
    )
    .await;

    let out = env.rb(&["run", "hi"]).await;

    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    let body = &requests[0];
    // A clean base has no instruction file above the scenario, so the request
    // has no block for them. When the base sits under a directory that has
    // one, the block is the owner's.
    if dirs_with_instruction_files(env.root()).is_empty()
        && let Some(block) = instruction_block(body)
    {
        panic!("an instruction block with no instruction file above the scenario:\n{block}");
    }
    for key in ["system", "tools"] {
        assert_eq!(
            requests[1][key], body[key],
            "{key} changed within a session"
        );
    }
}
