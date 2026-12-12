//! The status snapshot: what a client shows about a session at a glance,
//! worked out by the daemon so every client agrees on it.

use crate::model::ReasoningEffort;
use crate::usage::{SubscriptionUsage, Usage};
use serde::{Deserialize, Serialize};

/// How full the model's context window is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextStatus {
    /// Tokens the conversation holds after the last response: its whole
    /// prompt, cached or not, plus the reply that joins the next prompt.
    #[serde(default)]
    pub used: u64,
    /// The model's window. `None` when the catalog does not know it.
    #[serde(default)]
    pub window: Option<u32>,
    /// `used` over `window`, rounded to the nearest percent and held at 100.
    /// `None` without a window.
    #[serde(default)]
    pub percent: Option<u32>,
}

impl ContextStatus {
    pub fn of(used: u64, window: Option<u32>) -> Self {
        let percent = window.filter(|w| *w > 0).map(|window| {
            let window = u64::from(window);
            // Rounded half up in integers: no float rounding at .5.
            ((used.saturating_mul(100) + window / 2) / window).min(100) as u32
        });
        Self {
            used,
            window,
            percent,
        }
    }
}

/// Where the tokens of a request go, by what they carry. An estimate made
/// where the request is assembled, at the same four characters a token the
/// context figure estimates with, so the shares are a guide and not a bill.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBreakdown {
    /// The assembled system prompt: the base sections, the instruction
    /// files, the environment.
    #[serde(default)]
    pub system: u32,
    /// The schemas of the tools the request offers.
    #[serde(default)]
    pub tools: u32,
    /// The transcript messages the request sends, tool calls and results
    /// included.
    #[serde(default)]
    pub messages: u32,
    /// The pictures the request carries.
    #[serde(default)]
    pub attachments: u32,
    /// A partition of `messages`. Absent in records made by earlier builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<MessageTokens>,
}

/// Token estimates for the sent transcript. The content categories exclude
/// framing, pictures and the tool definitions in the parent breakdown.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MessageTokens {
    pub user: u32,
    pub assistant: u32,
    pub tool_calls: u32,
    pub tool_results: u32,
    pub skill_list: u32,
    pub skills: u32,
    pub summary: u32,
    pub notes: u32,
    pub mentions: u32,
    pub framing: u32,
}

impl MessageTokens {
    pub fn total(&self) -> u32 {
        [
            self.user,
            self.assistant,
            self.tool_calls,
            self.tool_results,
            self.skill_list,
            self.skills,
            self.summary,
            self.notes,
            self.mentions,
            self.framing,
        ]
        .into_iter()
        .fold(0, u32::saturating_add)
    }
}

impl ContextBreakdown {
    /// Every category together.
    pub fn total(&self) -> u32 {
        self.system
            .saturating_add(self.tools)
            .saturating_add(self.messages)
            .saturating_add(self.attachments)
    }
}

/// The tokens of the last response by what they were billed as. The parts do
/// not overlap: `input` is the prompt that was neither read from the cache
/// nor written to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSplit {
    #[serde(default)]
    pub input: u32,
    #[serde(default)]
    pub cache_read: u32,
    #[serde(default)]
    pub cache_write: u32,
    #[serde(default)]
    pub output: u32,
}

impl UsageSplit {
    pub fn of(usage: &Usage) -> Self {
        let cache_read = usage.cache_read_tokens.unwrap_or(0);
        // A write count the provider only estimated is plain input.
        let cache_write = match usage.cache_creation_estimated {
            true => 0,
            false => usage.cache_creation_tokens.unwrap_or(0),
        };
        Self {
            input: usage
                .input_tokens
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            cache_read,
            cache_write,
            output: usage.output_tokens,
        }
    }
}

/// What HEAD points at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GitHead {
    /// A branch with at least one commit.
    Branch { name: String },
    /// A branch no commit was made on yet.
    Unborn { name: String },
    /// A commit that no branch holds: the short id.
    Detached { commit: String },
}

impl GitHead {
    /// The branch's name, or `None` on a detached head.
    pub fn branch(&self) -> Option<&str> {
        match self {
            Self::Branch { name } | Self::Unborn { name } => Some(name),
            Self::Detached { .. } => None,
        }
    }
}

/// The branch a local branch follows, and how far the two have drifted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitUpstream {
    /// The upstream as git names it: `origin/main`.
    pub name: String,
    /// Commits the branch has that the upstream lacks.
    #[serde(default)]
    pub ahead: u32,
    /// Commits the upstream has that the branch lacks.
    #[serde(default)]
    pub behind: u32,
    /// The upstream is configured but its branch is gone, so the counts mean
    /// nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
}

/// How many files each kind of change touches. A file changed in the index
/// and again in the work tree counts under both `staged` and `unstaged`. A
/// file in conflict counts under `conflicts` alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitChanges {
    #[serde(default)]
    pub staged: u32,
    #[serde(default)]
    pub unstaged: u32,
    #[serde(default)]
    pub untracked: u32,
    #[serde(default)]
    pub conflicts: u32,
    /// How many paths differ in any way, conflicts included, each counted
    /// once however many ways it differs: what a person means by "3 files
    /// changed".
    #[serde(default)]
    pub paths: u32,
}

impl GitChanges {
    /// Nothing to commit, stage or resolve, and no file git does not know.
    pub fn is_clean(&self) -> bool {
        self.paths == 0
    }
}

/// A multi-step git command that stopped and waits for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOperation {
    Rebase,
    /// `git am`, applying a patch series.
    Am,
    Merge,
    CherryPick,
    Revert,
    Bisect,
}

impl GitOperation {
    /// The name a status line shows.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rebase => "rebase",
            Self::Am => "am",
            Self::Merge => "merge",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Bisect => "bisect",
        }
    }
}

/// Where a session's working directory stands in its git repository. A
/// directory outside every repository has none (`StatusSnapshot::git` is
/// `None`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatus {
    /// The top of the work tree.
    pub root: String,
    pub head: GitHead,
    /// `None` for a branch with no upstream, and on a detached head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<GitUpstream>,
    #[serde(default)]
    pub changes: GitChanges,
    /// A rebase, merge, cherry-pick, revert, am or bisect under way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<GitOperation>,
    /// The directory is a linked worktree (`git worktree add`), not the
    /// repository's main checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub linked_worktree: bool,
    /// The newest read failed or ran out of time, so this is the last one that
    /// worked and may be out of date.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
}

/// A session's state as a status line shows it. Each snapshot is complete: a
/// client replaces what it holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatusSnapshot {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    /// The reasoning effort the session's next turn runs with.
    #[serde(default)]
    pub effort: Option<ReasoningEffort>,
    /// The permission mode.
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub context: ContextStatus,
    /// The last response's tokens. `None` until the session has had one in
    /// this daemon's run.
    #[serde(default)]
    pub last_usage: Option<UsageSplit>,
    /// Where the context's tokens go, as the last request was assembled.
    /// `None` until a request has been made, and after a compaction or a
    /// rewind changed the conversation's shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakdown: Option<ContextBreakdown>,
    /// What the session has cost in US dollars. `None` when a response could
    /// not be priced, and `0` while nothing is billed, as on a flat plan.
    #[serde(default)]
    pub session_cost: Option<f64>,
    /// The provider's account windows. `None` for a provider that has none.
    #[serde(default)]
    pub rate_limits: Option<SubscriptionUsage>,
    /// Messages typed during a turn that wait for it to end.
    #[serde(default)]
    pub queued_inputs: u32,
    /// Background shell jobs that are running.
    #[serde(default)]
    pub running_jobs: u32,
    /// Child agents that are running.
    #[serde(default)]
    pub running_agents: u32,
    /// The session has self-dev rights: its agent may move the daemon onto
    /// a binary it built.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub self_dev: bool,
    /// The working directory's git repository. `None` outside one, and until
    /// the first read has finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitStatus>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_rounds_to_the_nearest_and_holds_at_100() {
        assert_eq!(ContextStatus::of(84_000, Some(200_000)).percent, Some(42));
        assert_eq!(ContextStatus::of(1_004, Some(1_000)).percent, Some(100));
        assert_eq!(ContextStatus::of(5_000, Some(1_000)).percent, Some(100));
        assert_eq!(ContextStatus::of(5, Some(1_000)).percent, Some(1));
        assert_eq!(ContextStatus::of(4, Some(1_000)).percent, Some(0));
        assert_eq!(ContextStatus::of(0, Some(1_000)).percent, Some(0));
    }

    #[test]
    fn no_window_means_no_percent() {
        assert_eq!(ContextStatus::of(5_000, None).percent, None);
        assert_eq!(ContextStatus::of(5_000, Some(0)).percent, None);
    }

    #[test]
    fn the_split_takes_the_cached_parts_out_of_the_input() {
        let usage = Usage {
            input_tokens: 10_000,
            output_tokens: 100,
            cache_creation_tokens: Some(4_000),
            cache_read_tokens: Some(5_000),
            ..Usage::default()
        };
        assert_eq!(
            UsageSplit::of(&usage),
            UsageSplit {
                input: 1_000,
                cache_read: 5_000,
                cache_write: 4_000,
                output: 100
            }
        );
    }

    #[test]
    fn an_estimated_cache_write_is_plain_input() {
        let usage = Usage {
            input_tokens: 900,
            cache_creation_tokens: Some(300),
            cache_creation_estimated: true,
            cache_read_tokens: Some(100),
            ..Usage::default()
        };
        let split = UsageSplit::of(&usage);
        assert_eq!((split.input, split.cache_write), (800, 0));
    }

    /// A snapshot from before the field, as an older daemon sent it or a
    /// saved view holds it, loads with no repository, and one with no
    /// repository writes none.
    #[test]
    fn a_snapshot_from_before_the_git_field_loads() {
        let old = serde_json::json!({
            "provider": "anthropic",
            "model": "m",
            "mode": "regular",
            "context": { "used": 10 },
            "queued_inputs": 0
        });
        let status: StatusSnapshot = serde_json::from_value(old).expect("an old snapshot loads");
        assert_eq!(status.git, None);
        let written = serde_json::to_value(&status).expect("writes");
        assert!(written.get("git").is_none(), "{written}");
    }

    #[test]
    fn the_git_state_has_the_shape_a_status_line_reads() {
        let git = GitStatus {
            root: "/work/repo".into(),
            head: GitHead::Branch {
                name: "main".into(),
            },
            upstream: Some(GitUpstream {
                name: "origin/main".into(),
                ahead: 2,
                behind: 0,
                gone: false,
            }),
            changes: GitChanges {
                staged: 1,
                unstaged: 2,
                untracked: 3,
                conflicts: 0,
                paths: 5,
            },
            operation: Some(GitOperation::CherryPick),
            linked_worktree: false,
            stale: false,
        };
        let expected = serde_json::json!({
            "root": "/work/repo",
            "head": { "kind": "branch", "name": "main" },
            "upstream": { "name": "origin/main", "ahead": 2, "behind": 0 },
            "changes": { "staged": 1, "unstaged": 2, "untracked": 3, "conflicts": 0, "paths": 5 },
            "operation": "cherry_pick"
        });
        assert_eq!(serde_json::to_value(&git).unwrap(), expected);
        assert_eq!(serde_json::from_value::<GitStatus>(expected).unwrap(), git);
    }

    #[test]
    fn a_detached_head_and_an_unborn_branch_name_what_they_are() {
        let detached = serde_json::json!({ "kind": "detached", "commit": "1bce100" });
        let head: GitHead = serde_json::from_value(detached).unwrap();
        assert_eq!(head.branch(), None);
        let unborn = serde_json::json!({ "kind": "unborn", "name": "main" });
        let head: GitHead = serde_json::from_value(unborn).unwrap();
        assert_eq!(head.branch(), Some("main"));
    }
}
