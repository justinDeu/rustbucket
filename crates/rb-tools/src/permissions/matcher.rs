use crate::permissions::request::{
    CommandFacts, PATH_SCOPE_TOOL, PermissionRequest, ResourceAccess, ResourceKind,
};
use crate::permissions::tool_name::ToolName;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMatcher {
    pub tool: Option<ToolName>,
    pub tag: Option<String>,
    /// The request must not carry this tag. Lets a rule cover "every shell
    /// command no classifier vouched for" without a second classifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_tag: Option<String>,
    pub command: Option<CommandMatcher>,
    /// Match a path-scope request for a directory inside this one. Standing
    /// approvals of "this directory" use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathMatcher>,
    /// Match a request for a URL on exactly this host: `docs.rs` covers
    /// `https://docs.rs/serde` and not `https://crates.io`, and not
    /// `https://api.docs.rs` either. Standing approvals of "this domain"
    /// use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// Matches the paths of a request: the directory of a path-scope request, or
/// the file a write tool names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMatcher {
    /// Every path of the request must be this directory or inside it. A
    /// relative or empty one matches nothing.
    pub inside: std::path::PathBuf,
    /// Whether the rule also covers writes. A rule without it covers reads
    /// only, so a read approval never grants a write.
    #[serde(default)]
    pub write: bool,
}

impl PathMatcher {
    fn matches(&self, req: &PermissionRequest) -> bool {
        let mut paths = req
            .resources
            .iter()
            .filter(|resource| resource.kind == ResourceKind::Path)
            .peekable();
        self.inside.is_absolute()
            && paths.peek().is_some()
            && paths.all(|resource| {
                (self.write || resource.access != ResourceAccess::Write)
                    && resource
                        .canonical
                        .as_ref()
                        .is_some_and(|dir| dir.starts_with(&self.inside))
            })
    }
}

/// Matches a shell command. Fields added after the first release are
/// optional on disk so approvals persisted by older builds still load.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMatcher {
    pub program: Option<String>,
    /// Leading arguments the command must start with.
    pub args: Vec<String>,
    pub allow_extra_args: bool,
    /// Reject pipelines and command lists: `|`, `;`, `&&`, `||`, `&`, and
    /// newlines between commands.
    pub no_pipe: bool,
    pub no_redirect: bool,
    pub no_subshell: bool,
    /// Match only a plain command (see `CommandFacts::commands`): literal
    /// words, no substitution or expansion, no redirection to a file. The
    /// program and arguments are then read with quotes removed. Implied by
    /// the argument filters below, which are meaningless on anything else.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain: bool,
    /// Options the command must not use, beyond the `args` prefix. See
    /// [`denies`] for how an entry matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_args: Vec<String>,
    /// Text no argument beyond the `args` prefix may contain, wherever it
    /// sits in the word. For what hides inside an option's value, which
    /// `deny_args` cannot see: git's `--format=%G?` runs gpg.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_text: Vec<String>,
    /// When non-empty, every argument beyond the `args` prefix must match an
    /// entry: exactly, or by prefix when the entry ends in `*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_args: Vec<String>,
    /// With `allow_args`: arguments that do not start with `-` (paths,
    /// patterns, values) are accepted without an entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_positional: bool,
    /// Arguments that must all be present, before any `--`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub require_args: Vec<String>,
    /// Match this exact command text and nothing else. Standing approvals
    /// use it; the other fields are then informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl RuleMatcher {
    /// Whether this is a standing allow for a directory outside the
    /// workspace: it decides only where a tool may reach.
    pub fn is_directory_allow(&self) -> bool {
        self.path.is_some()
            && self
                .tool
                .as_ref()
                .is_some_and(|tool| tool.as_str() == PATH_SCOPE_TOOL)
    }

    pub fn matches(&self, req: &PermissionRequest) -> bool {
        if let Some(tool) = &self.tool
            && req.tool != *tool
        {
            return false;
        }

        if let Some(tag) = &self.tag
            && !req.tags.iter().any(|candidate| candidate == tag)
        {
            return false;
        }

        if let Some(tag) = &self.not_tag
            && req.tags.iter().any(|candidate| candidate == tag)
        {
            return false;
        }

        if let Some(command_matcher) = &self.command {
            let Some(command) = &req.command else {
                return false;
            };
            if !command_matcher.matches(command) {
                return false;
            }
        }

        if let Some(path) = &self.path
            && !path.matches(req)
        {
            return false;
        }

        if let Some(domain) = &self.domain
            && !domain_matches(domain, req)
        {
            return false;
        }

        true
    }
}

/// Whether the request holds a URL resource whose host is `domain`. A URL
/// that does not parse has no host, so no domain rule covers it.
fn domain_matches(domain: &str, req: &PermissionRequest) -> bool {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    !domain.is_empty()
        && req.resources.iter().any(|resource| {
            resource.kind == ResourceKind::Url
                && crate::web_fetch::request_host(&resource.raw).is_some_and(|host| host == domain)
        })
}

impl CommandMatcher {
    /// Whether any filter inspects individual arguments.
    fn filters_args(&self) -> bool {
        !self.deny_args.is_empty()
            || !self.deny_text.is_empty()
            || !self.allow_args.is_empty()
            || !self.require_args.is_empty()
    }

    pub fn matches(&self, command: &CommandFacts) -> bool {
        if let Some(raw) = &self.raw {
            return command.raw.trim() == raw;
        }

        // Argument filters only mean something when the arguments are known,
        // so they force the plain view even if `plain` was left unset.
        let plain = self.plain || self.filters_args();
        let (program, args, has_glob) = if plain {
            let [only] = command.commands.as_slice() else {
                return false;
            };
            (
                Some(only.program.as_str()),
                only.args.as_slice(),
                only.has_glob,
            )
        } else {
            (
                command.program.as_deref(),
                command.args.as_slice(),
                command.has_glob,
            )
        };

        if let Some(expected) = &self.program
            && program != Some(expected.as_str())
        {
            return false;
        }

        if self.no_pipe && (command.has_pipe || command.has_list) {
            return false;
        }
        if self.no_redirect && command.has_redirect {
            return false;
        }
        if self.no_subshell && command.has_subshell {
            return false;
        }

        if !self.args.is_empty() {
            if args.len() < self.args.len() {
                return false;
            }

            let prefix_matches = self
                .args
                .iter()
                .zip(args.iter())
                .all(|(expected, actual)| expected == actual);

            if !prefix_matches {
                return false;
            }

            if !self.allow_extra_args && args.len() != self.args.len() {
                return false;
            }
        }

        if !self.filters_args() {
            return true;
        }

        // An unquoted glob can expand to any word, an option included.
        if has_glob {
            return false;
        }
        let extra = &args[self.args.len().min(args.len())..];
        if extra
            .iter()
            .any(|arg| self.deny_args.iter().any(|entry| denies(entry, arg)))
        {
            return false;
        }
        if extra.iter().any(|arg| {
            self.deny_text
                .iter()
                .any(|text| arg.contains(text.as_str()))
        }) {
            return false;
        }
        if !self.allow_args.is_empty()
            && !extra.iter().all(|arg| {
                self.allow_args.iter().any(|entry| allows(entry, arg))
                    || (self.allow_positional && !arg.starts_with('-'))
            })
        {
            return false;
        }
        let options = || extra.iter().take_while(|arg| arg.as_str() != "--");
        self.require_args
            .iter()
            .all(|required| options().any(|arg| arg == required))
    }
}

/// Whether `arg` uses the option a `deny_args` entry names. The entry's shape
/// picks the rule, so one list covers the ways a tool lets an option be
/// spelled:
///
/// - `--name`: also `--name=value` and any abbreviation (`--na`), which GNU
///   and git option parsers accept when unambiguous.
/// - `-x`: also inside a cluster (`-ax`) or with an attached value
///   (`-xfile`). This over-matches (`-fox`), which only costs a prompt.
/// - anything else, such as find's `-delete`: the exact word.
fn denies(entry: &str, arg: &str) -> bool {
    if let Some(long) = entry.strip_prefix("--") {
        let Some(rest) = arg.strip_prefix("--") else {
            return false;
        };
        let name = rest.split('=').next().unwrap_or(rest);
        !name.is_empty() && long.starts_with(name)
    } else if let Some(letter) = short_option_letter(entry) {
        arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains(letter)
    } else {
        arg == entry
    }
}

/// The letter of a single-letter option such as `-o`.
fn short_option_letter(entry: &str) -> Option<char> {
    let mut chars = entry.strip_prefix('-')?.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), None) if letter != '-' => Some(letter),
        _ => None,
    }
}

/// Whether `arg` matches an `allow_args` entry. A trailing `*` makes the
/// entry a prefix. No pattern matches a bare `--`: after it every word is an
/// operand whatever it looks like, so `--` has to be listed by itself.
fn allows(entry: &str, arg: &str) -> bool {
    match entry.strip_suffix('*') {
        Some(prefix) => arg != "--" && arg.starts_with(prefix),
        None => arg == entry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::request::{CwdFacts, PermissionCategory, PermissionRequest};
    use crate::permissions::shell::analyze_shell_command;
    use crate::permissions::tool_name::ToolName;
    use std::path::PathBuf;

    fn req() -> PermissionRequest {
        PermissionRequest {
            session_id: "s1".to_string(),
            mode: "regular".to_string(),
            tool: ToolName::Shell,
            category: PermissionCategory::Execute,
            cwd: CwdFacts {
                raw: PathBuf::from("/workspace/project"),
                canonical: PathBuf::from("/workspace/project"),
                inside_workspace: true,
            },
            command: None,
            resources: Vec::new(),
            tags: vec!["tool.shell".to_string(), "category.execute".to_string()],
            reroot: None,
        }
    }

    fn with_command(mut r: PermissionRequest, cmd: &str) -> PermissionRequest {
        r.command = Some(analyze_shell_command(cmd));
        r
    }

    #[test]
    fn each_filter_matches_what_it_names() {
        let program = |program: &str| RuleMatcher {
            command: Some(CommandMatcher {
                program: Some(program.to_string()),
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        let cases = [
            (
                "no filter matches anything",
                RuleMatcher::default(),
                req(),
                true,
            ),
            (
                "the named tool",
                RuleMatcher {
                    tool: Some(ToolName::Shell),
                    ..RuleMatcher::default()
                },
                req(),
                true,
            ),
            (
                "a different tool",
                RuleMatcher {
                    tool: Some(ToolName::ReadFile),
                    ..RuleMatcher::default()
                },
                req(),
                false,
            ),
            (
                "a tag the request carries",
                RuleMatcher {
                    tag: Some("tool.shell".to_string()),
                    ..RuleMatcher::default()
                },
                req(),
                true,
            ),
            (
                "the same program",
                program("cargo"),
                with_command(req(), "cargo test"),
                true,
            ),
        ];
        for (what, matcher, request, expected) in cases {
            assert_eq!(matcher.matches(&request), expected, "{what}");
        }
    }

    #[test]
    fn tag_filter_rejects_when_tag_absent() {
        let m = RuleMatcher {
            tag: Some("category.network".to_string()),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&req()));
    }

    #[test]
    fn command_program_rejects_different_program() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                program: Some("cargo".to_string()),
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "make build")));
    }

    #[test]
    fn command_matcher_rejects_when_request_has_no_command() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                program: Some("cargo".to_string()),
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&req()));
    }

    #[test]
    fn args_prefix_without_allow_extra_rejects_extra_args() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                args: vec!["test".to_string()],
                allow_extra_args: false,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "cargo test --workspace")));
    }

    #[test]
    fn args_prefix_with_allow_extra_accepts_extra_args() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                args: vec!["test".to_string()],
                allow_extra_args: true,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(m.matches(&with_command(req(), "cargo test --workspace")));
    }

    #[test]
    fn args_prefix_rejects_when_actual_args_shorter_than_expected() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                args: vec!["test".to_string(), "--workspace".to_string()],
                allow_extra_args: false,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "cargo test")));
    }

    #[test]
    fn args_prefix_rejects_when_prefix_does_not_match() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                args: vec!["build".to_string()],
                allow_extra_args: true,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "cargo test")));
    }

    #[test]
    fn no_pipe_rejects_piped_command() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                no_pipe: true,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "cargo test | tee out.txt")));
    }

    #[test]
    fn no_redirect_rejects_redirect_command() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                no_redirect: true,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "echo hi > file.txt")));
    }

    #[test]
    fn no_subshell_rejects_subshell_command() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                no_subshell: true,
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(!m.matches(&with_command(req(), "echo $(whoami)")));
    }

    #[test]
    fn deny_text_rejects_an_argument_containing_it() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                program: Some("git".to_string()),
                allow_extra_args: true,
                deny_text: vec!["%G".to_string()],
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(m.matches(&with_command(req(), "git log --format=%h")));
        assert!(!m.matches(&with_command(req(), "git log --format=%G?")));
        assert!(!m.matches(&with_command(req(), "git log '--pretty=format:%h %GS'")));
        // Quoting does not hide it.
        assert!(!m.matches(&with_command(req(), "git log \"--format=%G?\"")));
    }

    #[test]
    fn deny_text_ignores_the_args_prefix() {
        let m = RuleMatcher {
            command: Some(CommandMatcher {
                program: Some("git".to_string()),
                args: vec!["signature".to_string()],
                allow_extra_args: true,
                deny_text: vec!["signature".to_string()],
                ..CommandMatcher::default()
            }),
            ..RuleMatcher::default()
        };
        assert!(m.matches(&with_command(req(), "git signature list")));
        assert!(!m.matches(&with_command(req(), "git signature list signature")));
    }
}
