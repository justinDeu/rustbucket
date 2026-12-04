//! Tool descriptors: what a tool is called, what it takes, and what the
//! permission engine needs to judge a call.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCategory {
    Read,
    Write,
    Execute,
    Network,
    /// A tool that is none of the others: a script's own notes or state.
    Other,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub category: ToolCategory,
    pub permission: ToolPermissionSpec,
    /// Whether calls of this tool may run beside each other.
    #[serde(default, skip_serializing_if = "Concurrency::is_exclusive")]
    pub concurrency: Concurrency,
}

/// How a tool's calls in one batch run. The executor runs consecutive
/// `Shared` calls of a batch at the same time, and every other call alone, in
/// the order the model made them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    /// The call runs alone.
    #[default]
    Exclusive,
    /// The call may run beside the other shared calls next to it.
    Shared,
}

impl Concurrency {
    pub fn is_exclusive(&self) -> bool {
        *self == Self::Exclusive
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolPermissionSpec {
    pub category: ToolCategory,
    pub params: Vec<PermissionParamSpec>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermissionParamSpec {
    Path {
        name: String,
        access: String,
    },
    ShellCommand {
        name: String,
    },
    /// A parameter naming the directory a shell command runs in. The command
    /// is the same text in any directory, but what it does is not: a git
    /// command runs the config of the repository it starts in. A call whose
    /// directory is not the session's working directory is tagged
    /// `shell.workdir`, and no command classifier vouches for it.
    ShellWorkdir {
        name: String,
    },
    /// A parameter holding a URL. The permission request records it as a
    /// resource, so a rule can name the domain.
    Url {
        name: String,
    },
    /// The tool is a tool of an MCP server. Names no argument: it carries
    /// the server and the tool's own name, so rules and hooks know them
    /// without parsing the model-visible name, and the tags the host vouches
    /// for (trusted annotations, `mcp.requires_user`).
    Mcp {
        server: String,
        tool: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
    },
    /// The tool runs one program with these arguments, started directly
    /// with no shell. The permission request carries them as command facts,
    /// so a command classifier and a rule judge the program the tool runs and
    /// not the tool's name.
    Process {
        program: String,
        args: Vec<String>,
    },
    /// Tags the host puts on every request of the tool, such as who defined
    /// it. A script cannot tag its own tool another way.
    Tags {
        tags: Vec<String>,
    },
    /// What a call does when no rule of the mode decides it, in place of the
    /// mode's default. A matching rule still decides, so a deny rule wins.
    DefaultEffect {
        effect: ToolEffect,
    },
}

/// The two effects a tool may declare as its own default. A tool never
/// declares a deny: that is a rule's job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    Allow,
    Ask,
}

/// What a tool run did to one file, for a UI that draws a diff. A tool puts
/// `{"diff": [FileDiff, ...]}` in `ToolOutput.display`. The model never sees
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub kind: DiffKind,
    pub hunks: Vec<Hunk>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Created,
    Modified,
    Deleted,
}

/// One run of changes with its context lines. Line numbers are 1-based. A
/// side with no lines (a created file's old side) starts at the line before
/// it, so at 0 when it has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    /// The line without its line ending.
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Context,
    Add,
    Remove,
}

impl FileDiff {
    /// Lines added and lines removed across every hunk.
    pub fn counts(&self) -> (usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        for line in self.hunks.iter().flat_map(|hunk| &hunk.lines) {
            match line.kind {
                LineKind::Add => added += 1,
                LineKind::Remove => removed += 1,
                LineKind::Context => {}
            }
        }
        (added, removed)
    }

    /// The `display` payload of a tool output that changed these files.
    pub fn display(diffs: &[FileDiff]) -> serde_json::Value {
        serde_json::json!({ "diff": diffs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A descriptor written before the field reads as exclusive, and an
    // exclusive one serializes as it did then.
    #[test]
    fn concurrency_defaults_to_exclusive_and_is_left_out_when_it_is() {
        let json = serde_json::json!({
            "name": "t",
            "description": "d",
            "input_schema": {"type": "object"},
            "category": "Read",
            "permission": {"category": "Read", "params": []},
        });
        let mut descriptor: ToolDescriptor = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(descriptor.concurrency, Concurrency::Exclusive);
        assert_eq!(serde_json::to_value(&descriptor).unwrap(), json);

        descriptor.concurrency = Concurrency::Shared;
        assert_eq!(
            serde_json::to_value(&descriptor).unwrap()["concurrency"],
            "shared"
        );
    }

    #[test]
    fn a_file_diff_serializes_in_the_documented_shape() {
        let diff = FileDiff {
            path: "src/a.rs".into(),
            kind: DiffKind::Modified,
            hunks: vec![Hunk {
                old_start: 2,
                old_lines: 2,
                new_start: 2,
                new_lines: 2,
                lines: vec![
                    DiffLine {
                        kind: LineKind::Context,
                        text: "a".into(),
                    },
                    DiffLine {
                        kind: LineKind::Remove,
                        text: "b".into(),
                    },
                    DiffLine {
                        kind: LineKind::Add,
                        text: "c".into(),
                    },
                ],
            }],
        };
        let json = serde_json::json!({
            "path": "src/a.rs",
            "kind": "modified",
            "hunks": [{
                "old_start": 2, "old_lines": 2, "new_start": 2, "new_lines": 2,
                "lines": [
                    {"kind": "context", "text": "a"},
                    {"kind": "remove", "text": "b"},
                    {"kind": "add", "text": "c"},
                ],
            }],
        });
        assert_eq!(serde_json::to_value(&diff).unwrap(), json);
        assert_eq!(
            serde_json::from_value::<FileDiff>(json.clone()).unwrap(),
            diff
        );
        assert_eq!(diff.counts(), (1, 1));
        assert_eq!(FileDiff::display(&[diff])["diff"][0], json);
    }
}
