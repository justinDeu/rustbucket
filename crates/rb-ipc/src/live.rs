//! Live sessions, their trees and their clients.
//!
//! A client attaches to a session tree: a top-level session and the child
//! agents under it. Its focus is the node it views and steers, the top-level
//! session or a child it watches. The daemon and the clients share the tree
//! types and the one rule that turns a child's address into a node.

use crate::{ClientKind, SessionWork};
use rb_schema::ipc::{AgentRunStatus, RunInfo};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// How many generations of children a tree follows.
const MAX_DEPTH: u32 = 64;

/// A client attached to a live session, or a hold kept for one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// The daemon's id for this attachment: unique across the sessions of
    /// one daemon, and the id `DetachClient` names.
    pub id: u64,
    pub kind: ClientKind,
    /// The name the client gave in `Hello`.
    pub name: String,
    /// The client's process, when the socket said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
    /// The `instance` of the client's `Hello`: the same on every reconnect
    /// of one process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// Unix seconds when it attached.
    pub attached_at: u64,
    /// It owns the session's input: it may type, and the others only watch.
    pub owns_input: bool,
    /// The child session it views, or none when it views the top-level
    /// session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    /// A client gone away whose process lives, held for until it comes back
    /// or exits. It has no connection.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub return_hold: bool,
    /// A connection that asked to close the session when it ends
    /// (`rustbucket run`, `rustbucket mcp serve`) and holds it until then,
    /// attached or not. Listed as the connection's client, besides its
    /// attachment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner_hold: bool,
}

/// Who did something to a client: enough to name it in a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRef {
    pub kind: ClientKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<i32>,
}

impl ClientRef {
    /// How a message names the client: `rustbucket-cli (pid 4242)`.
    pub fn describe(&self) -> String {
        let name = if self.name.is_empty() {
            "another client"
        } else {
            self.name.as_str()
        };
        match self.pid {
            Some(pid) => format!("{name} (pid {pid})"),
            None => name.to_string(),
        }
    }
}

impl From<&ClientInfo> for ClientRef {
    fn from(client: &ClientInfo) -> Self {
        Self {
            kind: client.kind,
            name: client.name.clone(),
            pid: client.pid,
        }
    }
}

/// A child agent of a live session, with the children it started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveChild {
    /// The child's session id.
    pub id: String,
    /// The short name for addressing it (`@alias`), unique among the
    /// children of its parent.
    pub alias: String,
    pub agent: String,
    pub status: AgentRunStatus,
    /// Generations below the top-level session: 0 for its own children.
    pub depth: u32,
    pub children: Vec<LiveChild>,
}

/// One live top-level session, its tree and its clients.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSession {
    pub id: String,
    /// The session's title, or the start of its first prompt.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    /// The permission mode now in effect.
    pub mode: String,
    /// A turn runs, or waits on an approval.
    pub turn: bool,
    /// What runs besides the turn.
    pub work: SessionWork,
    pub clients: Vec<ClientInfo>,
    pub children: Vec<LiveChild>,
}

impl LiveChild {
    /// The children of `root` in `runs`, each with its own below it, in the
    /// order of `runs`. A run whose parent is not in the tree is left out.
    pub fn tree(root: &str, runs: &[RunInfo]) -> Vec<LiveChild> {
        let mut seen = HashSet::new();
        seen.insert(root.to_string());
        Self::below(root, runs, 0, &mut seen)
    }

    fn below(
        parent: &str,
        runs: &[RunInfo],
        depth: u32,
        seen: &mut HashSet<String>,
    ) -> Vec<LiveChild> {
        if depth >= MAX_DEPTH {
            return Vec::new();
        }
        let mut out = Vec::new();
        for run in runs.iter().filter(|run| run.parent_session_id == parent) {
            // A roster is a forest: an id seen twice would loop forever.
            if !seen.insert(run.run_id.clone()) {
                continue;
            }
            out.push(LiveChild {
                id: run.run_id.clone(),
                alias: run.alias.clone(),
                agent: run.agent.clone(),
                status: run.status,
                depth,
                children: Self::below(&run.run_id, runs, depth + 1, seen),
            });
        }
        out
    }

    /// The child `id` at any depth.
    pub fn find<'a>(children: &'a [LiveChild], id: &str) -> Option<&'a LiveChild> {
        for child in children {
            if child.id == id {
                return Some(child);
            }
            if let Some(found) = Self::find(&child.children, id) {
                return Some(found);
            }
        }
        None
    }

    /// The path of aliases from the top-level session to the child `id`:
    /// `@a/b`.
    pub fn path_of(children: &[LiveChild], id: &str) -> Option<String> {
        for child in children {
            if child.id == id {
                return Some(format!("@{}", child.alias));
            }
            if let Some(rest) = Self::path_of(&child.children, id) {
                return Some(format!("@{}/{}", child.alias, rest.trim_start_matches('@')));
            }
        }
        None
    }
}

/// Why an address names no child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoSuchChild(pub String);

impl std::fmt::Display for NoSuchChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoSuchChild {}

/// The child `target` names in the tree `children`: a full session id, at any
/// depth, or `@alias` for a child of the top-level session, or `@a/b` for a
/// child `b` of the child `a`. The one place an address is read.
pub fn resolve_child<'a>(
    children: &'a [LiveChild],
    target: &str,
) -> Result<&'a LiveChild, NoSuchChild> {
    let Some(path) = target.strip_prefix('@') else {
        return LiveChild::find(children, target)
            .ok_or_else(|| NoSuchChild(format!("no child {target} in this session's tree")));
    };
    let mut level = children;
    let mut found: Option<&LiveChild> = None;
    for (index, alias) in path.split('/').enumerate() {
        if alias.is_empty() {
            return Err(NoSuchChild(format!("{target} is not an address")));
        }
        let next = level.iter().find(|child| child.alias == alias);
        let Some(next) = next else {
            return Err(NoSuchChild(match found {
                Some(parent) if index > 0 => {
                    format!("@{} has no child @{alias}", parent.alias)
                }
                _ => format!("no child @{alias} in this session's tree"),
            }));
        };
        level = &next.children;
        found = Some(next);
    }
    found.ok_or_else(|| NoSuchChild(format!("{target} is not an address")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, parent: &str, alias: &str, status: AgentRunStatus) -> RunInfo {
        serde_json::from_value(serde_json::json!({
            "run_id": id,
            "parent_session_id": parent,
            "agent": "explore",
            "status": status,
            "message": null,
            "alias": alias,
        }))
        .unwrap()
    }

    fn runs() -> Vec<RunInfo> {
        vec![
            run("c1", "top", "scout", AgentRunStatus::Running),
            run("c2", "top", "writer", AgentRunStatus::Succeeded),
            run("g1", "c1", "digger", AgentRunStatus::Running),
            run("lost", "elsewhere", "stray", AgentRunStatus::Running),
        ]
    }

    #[test]
    fn a_tree_nests_the_runs_under_their_parents() {
        let tree = LiveChild::tree("top", &runs());
        let shape: Vec<_> = tree
            .iter()
            .map(|c| (c.id.as_str(), c.depth, c.children.len()))
            .collect();
        assert_eq!(shape, [("c1", 0, 1), ("c2", 0, 0)]);
        assert_eq!(tree[0].children[0].id, "g1");
        assert_eq!(tree[0].children[0].depth, 1);
        assert!(LiveChild::find(&tree, "lost").is_none());
    }

    #[test]
    fn a_roster_that_loops_ends() {
        let mut looped = runs();
        looped.push(run("top", "g1", "again", AgentRunStatus::Running));
        let tree = LiveChild::tree("top", &looped);
        assert_eq!(tree.len(), 2);
    }

    #[test]
    fn an_address_is_an_id_an_alias_or_a_path_of_aliases() {
        let tree = LiveChild::tree("top", &runs());
        assert_eq!(resolve_child(&tree, "g1").unwrap().alias, "digger");
        assert_eq!(resolve_child(&tree, "@scout").unwrap().id, "c1");
        assert_eq!(resolve_child(&tree, "@scout/digger").unwrap().id, "g1");
        assert_eq!(
            LiveChild::path_of(&tree, "g1").as_deref(),
            Some("@scout/digger")
        );
        // An alias names a child of the top-level session only.
        assert!(resolve_child(&tree, "@digger").is_err());
        assert_eq!(
            resolve_child(&tree, "@scout/nobody").unwrap_err().0,
            "@scout has no child @nobody"
        );
        assert!(resolve_child(&tree, "@").is_err());
        assert!(resolve_child(&tree, "@scout/").is_err());
        assert!(resolve_child(&tree, "nobody").is_err());
    }
}
