//! The path-scope gate: which paths of a file-tool call fall outside the
//! workspace, and what the permission policy says about each directory.
//!
//! The tool's own permission request is decided first, as for every tool.
//! This runs next and asks about each directory the call reaches outside the
//! session's workspace roots, as a request of its own (tool `path_scope`,
//! category `category.path_scope`). Keeping it apart is what lets a standing
//! allow for `edit_file` stay inside the directories the user named.

use crate::ToolDescriptor;
use crate::permissions::request::{PATH_SENSITIVE_TAG, build_scope_request};
use crate::permissions::{PermissionEffect, PermissionEngine, ToolName};
use crate::scope::{
    PathAccess, ScopeNeed, ScopeRoots, absolute, canonicalize_lenient, scope_needs,
};
use anyhow::{Result, anyhow};
use rb_schema::tool::PermissionParamSpec;
use std::path::Path;

/// The tools whose directory walks skip what the read deny list covers
/// (`SearchRoot::walker`, `list_directory`). A search from a directory above
/// a denied path is safe for them; any other tool that reads a tree must ask.
const WALK_FILTERED_TOOLS: [&str; 3] = ["grep", "glob", "read_file"];

/// What the policy decided about the outside paths of one call.
#[derive(Debug, PartialEq, Eq)]
pub enum ScopeVerdict {
    /// Every path is inside a root, or the policy allows the directories.
    /// `allowed` lists the directories the policy allowed: they are settled
    /// and the call may use them when it runs.
    Clear { allowed: Vec<ScopeNeed> },
    /// The user must decide about these directories.
    Ask {
        needs: Vec<ScopeNeed>,
        /// Directories the policy already allowed for this call.
        allowed: Vec<ScopeNeed>,
        reason: String,
        matched_rules: Vec<String>,
    },
    /// The policy refuses a directory. The reason is the tool result.
    Deny { reason: String },
}

/// What the gate needs to judge a session's calls: the engine, who is asking
/// in which mode, and the directories the session may use.
pub struct ScopeGate<'a> {
    pub engine: &'a PermissionEngine,
    pub session_id: &'a str,
    pub mode: &'a str,
    pub cwd: &'a Path,
    pub scope: &'a ScopeRoots,
}

impl ScopeGate<'_> {
    /// Judge the paths of the call to `tool` with `input`.
    ///
    /// A deny on any directory wins, then an ask on any. Directories the
    /// policy allows (a standing allow, or a mode that allows by default)
    /// are returned as `allowed`, so the caller can carry them to the run.
    pub fn check(
        &self,
        tool: &ToolName,
        descriptor: &ToolDescriptor,
        input: &serde_json::Value,
    ) -> Result<ScopeVerdict> {
        let mut asked: Vec<ScopeNeed> = Vec::new();
        let mut allowed: Vec<ScopeNeed> = Vec::new();
        let mut matched_rules: Vec<String> = Vec::new();
        let mut needs = scope_needs(descriptor, input, self.cwd, self.scope);
        // A read the deny list covers asks inside the roots too.
        let outside = needs.len();
        needs.extend(self.sensitive_inside(tool, descriptor, input));
        let mut inside_asked = 0;
        for (index, need) in needs.into_iter().enumerate() {
            // A write into an isolated child's parent workspace is refused
            // outright, whatever the policy would allow: the child's own copy
            // exists so the real tree stays untouched, and no approval may
            // change that.
            if need.access == PathAccess::Write
                && let Some(reason) = self.scope.write_refusal_for(&need.path, self.cwd)
            {
                return Ok(ScopeVerdict::Deny { reason });
            }
            let mut request =
                build_scope_request(self.session_id, self.mode, tool, &need, self.cwd);
            // A sensitive read asks even where the mode allows reads
            // anywhere: the deny list and the harness's own directories
            // never open on a rule's say so.
            if need.access == PathAccess::Read
                && (self
                    .engine
                    .read_is_sensitive(&need.dir, &need.path, self.cwd)
                    || (!filters_walk(tool)
                        && self.engine.read_reaches_denied(&need.path, self.cwd)))
            {
                request.tags.push(PATH_SENSITIVE_TAG.to_string());
            }
            let decision = self
                .engine
                .evaluate(request, self.mode)
                .map_err(|e| anyhow!("path scope evaluation failed: {e}"))?;
            match decision.effect {
                PermissionEffect::Allow => allowed.push(need),
                PermissionEffect::Ask => {
                    matched_rules.extend(decision.matched_rules);
                    inside_asked += usize::from(index >= outside);
                    asked.push(need);
                }
                PermissionEffect::Deny => {
                    return Ok(ScopeVerdict::Deny {
                        reason: refusal(tool, std::slice::from_ref(&need)),
                    });
                }
                PermissionEffect::Pass => {
                    return Err(anyhow!(
                        "path scope decision returned Pass; refusing {}",
                        need.dir.display()
                    ));
                }
            }
        }
        if asked.is_empty() {
            return Ok(ScopeVerdict::Clear { allowed });
        }
        matched_rules.dedup();
        let reason = if inside_asked == asked.len() {
            let paths: Vec<&str> = asked.iter().map(|n| n.path.as_str()).collect();
            format!(
                "{tool} wants to read {}, which the read deny list covers.",
                paths.join(", ")
            )
        } else {
            question(tool, &asked)
        };
        Ok(ScopeVerdict::Ask {
            reason,
            needs: asked,
            allowed,
            matched_rules,
        })
    }
}

impl ScopeGate<'_> {
    /// The reads of the call that lie inside the roots and that the read deny
    /// list or a harness directory covers.
    pub(crate) fn sensitive_inside(
        &self,
        tool: &ToolName,
        descriptor: &ToolDescriptor,
        input: &serde_json::Value,
    ) -> Vec<ScopeNeed> {
        let mut found: Vec<ScopeNeed> = Vec::new();
        for spec in &descriptor.permission.params {
            let PermissionParamSpec::Path { name, access } = spec else {
                continue;
            };
            if PathAccess::from_spec(access) != PathAccess::Read {
                continue;
            }
            let Some(raw) = input
                .get(name)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
            else {
                continue;
            };
            let Some(canonical) = canonicalize_lenient(&absolute(raw, self.cwd)) else {
                continue;
            };
            if !self.scope.allows(&canonical, PathAccess::Read) {
                continue;
            }
            let dir = if canonical.is_dir() {
                canonical
            } else {
                canonical
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or(canonical)
            };
            if (self.engine.read_is_denied(&dir, raw, self.cwd)
                || (!filters_walk(tool) && self.engine.read_reaches_denied(raw, self.cwd)))
                && !found.iter().any(|n| n.path == raw)
            {
                found.push(ScopeNeed {
                    dir,
                    access: PathAccess::Read,
                    path: raw.to_string(),
                });
            }
        }
        found
    }
}

fn filters_walk(tool: &ToolName) -> bool {
    WALK_FILTERED_TOOLS.contains(&tool.as_str())
}

/// The text of the approval card: what the tool wants and what each answer
/// does to the workspace. A read opens the directory read-only, so a later
/// write there asks again, and the text says so.
fn question(tool: &ToolName, needs: &[ScopeNeed]) -> String {
    let wants: Vec<String> = needs
        .iter()
        .map(|n| format!("{} {}", verb(n.access), n.dir.display()))
        .collect();
    let opens: Vec<String> = needs
        .iter()
        .map(|n| {
            let access = match n.access {
                PathAccess::Read => "read-only",
                PathAccess::Write => "read and write",
            };
            format!("{} to the workspace, {access}", n.dir.display())
        })
        .collect();
    let mut text = format!(
        "{tool} wants to {}, outside the workspace. Session and project answers add {}.",
        wants.join(" and "),
        opens.join("; "),
    );
    if needs.iter().any(|n| n.access == PathAccess::Read) {
        text.push_str(" A later write to a read-only directory asks again.");
    }
    text
}

/// The tool result when the policy refuses the call.
fn refusal(tool: &ToolName, needs: &[ScopeNeed]) -> String {
    let dirs: Vec<String> = needs.iter().map(|n| n.dir.display().to_string()).collect();
    format!(
        "{tool} was refused: {} is outside the workspace and the permission mode does not \
         allow it. The user can add the directory with /add-dir {}.",
        dirs.join(", "),
        dirs.join(" "),
    )
}

fn verb(access: PathAccess) -> &'static str {
    match access {
        PathAccess::Read => "read",
        PathAccess::Write => "write",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn need(dir: &str, access: PathAccess) -> ScopeNeed {
        ScopeNeed {
            dir: PathBuf::from(dir),
            access,
            path: format!("{dir}/f"),
        }
    }

    #[test]
    fn a_read_question_says_the_directory_opens_read_only() {
        let tool = ToolName::from_str("read_file");
        let text = question(&tool, &[need("/srv/data", PathAccess::Read)]);
        assert!(text.contains("read /srv/data"), "{text}");
        assert!(
            text.contains("add /srv/data to the workspace, read-only."),
            "{text}"
        );
        assert!(
            text.contains("A later write to a read-only directory asks again."),
            "{text}"
        );
        assert!(!text.contains("read and write"), "{text}");
    }

    #[test]
    fn a_write_question_says_the_directory_opens_for_writing() {
        let tool = ToolName::from_str("edit_file");
        let text = question(&tool, &[need("/srv/out", PathAccess::Write)]);
        assert!(text.contains("write /srv/out"), "{text}");
        assert!(
            text.contains("add /srv/out to the workspace, read and write."),
            "{text}"
        );
        assert!(!text.contains("asks again"), "{text}");
    }

    #[test]
    fn a_mixed_question_names_the_access_of_each_directory() {
        let tool = ToolName::from_str("grep");
        let text = question(
            &tool,
            &[need("/a", PathAccess::Read), need("/b", PathAccess::Write)],
        );
        assert!(text.contains("/a to the workspace, read-only"), "{text}");
        assert!(
            text.contains("/b to the workspace, read and write"),
            "{text}"
        );
        assert!(
            text.contains("A later write to a read-only directory asks again."),
            "{text}"
        );
    }
}
