use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::permissions::scope;
use crate::permissions::shell::analyze_shell_command;
use crate::permissions::tool_name::ToolName;
use crate::scope::{PathAccess, ScopeNeed, absolute, canonicalize_lenient};
use rb_schema::tool::{PermissionParamSpec, ToolCategory, ToolDescriptor};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub session_id: String,
    pub mode: String,
    pub tool: ToolName,
    pub category: PermissionCategory,
    pub cwd: CwdFacts,
    pub command: Option<CommandFacts>,
    pub resources: Vec<ResourceFacts>,
    pub tags: Vec<String>,
    /// Where a shell call runs when the line itself says so: a leading `cd`
    /// into the workspace roots, or a `workdir` inside them. The classifiers
    /// judge [`ShellReroot::facts`] — the command as it reads in that
    /// directory — while `command` keeps the line as typed, so a config rule
    /// or a standing approval still reads the whole line. See
    /// [`SHELL_CD_INSIDE_TAG`] and `PermissionRegistry::classify`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reroot: Option<ShellReroot>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionCategory {
    Read,
    Write,
    Execute,
    Network,
    Spawn,
    /// A tool that is none of the others (a script's own).
    Other,
    /// A file tool reaching outside the session's workspace roots. Decided
    /// apart from the tool's own request, so a standing allow for the tool
    /// never covers a new directory.
    PathScope,
}

/// Tool name of a path-scope request. Rules target it with
/// `when = { tool = "path_scope" }`.
pub const PATH_SCOPE_TOOL: &str = "path_scope";

/// Tag of a shell call that runs somewhere other than the session's working
/// directory. The command classifiers describe a command line, and a command
/// line means what the directory it starts in makes it mean: `git status`
/// runs the `core.fsmonitor` of the repository it starts in. So the
/// classifiers do not judge such a call at all (see
/// `PermissionRegistry::classify`), the way `cd` has no entry in the
/// read-only catalog — unless the request also carries
/// [`SHELL_CD_INSIDE_TAG`], which says where the call runs.
pub const SHELL_WORKDIR_TAG: &str = "shell.workdir";

/// Tag of a shell call that runs in a directory inside the workspace roots
/// that the call itself names: a leading `cd <root>/.. &&`, or a `workdir`
/// inside the roots. The classifiers judge the re-rooted command (see
/// [`PermissionRequest::reroot`]) — `cd crates/x && git log` is a `git log`
/// in a repository of the workspace — while a directory outside the roots,
/// or one the line reaches by `..` or a symlink, keeps the call unclassified.
pub const SHELL_CD_INSIDE_TAG: &str = "shell.cd_inside";

/// Tag of a path-scope request whose read is sensitive: a path on the read
/// deny list (`rb.opt.permissions.read_deny` over the shipped defaults) or
/// inside one of the harness's own directories. A mode that allows reads
/// anywhere allows these only when it says so, and no reviewer settles them:
/// the owner answers.
pub const PATH_SENSITIVE_TAG: &str = "path.sensitive";

/// Tag the read-only shell catalog puts on a command line it vouches for.
/// The classifiers own the `effect` family; this is the one the host reads
/// (a read-only-allowed shell call runs with the programs a repository names
/// turned off, whatever the mode says).
pub const EFFECT_READ_ONLY_TAG: &str = "effect.read_only";

/// The families of the tags the host puts on a request (`tool.*`,
/// `category.*`, `access.*`, `via.*`, `mcp.*`, `shell.*`, `plan.*`,
/// `path.*`). The host alone states these facts: no plugin owns one of the
/// families, and no plugin may take one's name, since a plugin owns the tags
/// under its own name (plugins 1.3).
pub const HOST_TAG_FAMILIES: &[&str] = &[
    "access", "category", "mcp", "plan", "path", "shell", "tool", "via",
];

/// Where a shell call runs its command, when the line says so itself: a
/// leading `cd <dir> &&` with the directory inside the workspace roots, or a
/// `workdir` inside them. `facts` is the command as it reads in `dir` — the
/// rest of the line after the `cd`, or the whole line for a `workdir` — so
/// the classifiers can judge it where it runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellReroot {
    /// The directory the command runs in, canonical.
    pub dir: PathBuf,
    /// The command as it reads in `dir`.
    pub facts: CommandFacts,
}

/// The family of `tag`: what comes before its first dot.
pub fn tag_family(tag: &str) -> Option<&str> {
    tag.split_once('.').map(|(family, _)| family)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CwdFacts {
    pub raw: PathBuf,
    pub canonical: PathBuf,
    /// Always `true`: the session cwd *is* the workspace root, so it is
    /// trivially inside the workspace. Resource paths are scoped relative to
    /// this same cwd (see `ResourceFacts::inside_workspace`), so there is no
    /// separate workspace anchor to compare against. Kept for symmetry with
    /// `ResourceFacts` and to keep the serialized request shape stable.
    pub inside_workspace: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandFacts {
    pub raw: String,
    pub parse_state: ShellParseState,
    /// First word of the first command, with quotes removed.
    pub program: Option<String>,
    /// Remaining words of a `Simple` command, with quotes removed. Empty for
    /// anything else: the words of a compound line do not describe it.
    pub args: Vec<String>,
    pub has_pipe: bool,
    pub has_redirect: bool,
    /// Command or process substitution, backticks, or `( ... )` grouping.
    pub has_subshell: bool,
    /// An unquoted `*`, `?` or `[` that the shell may expand to file names.
    pub has_glob: bool,
    pub classified: bool,
    /// Commands are chained with `;`, `&&`, `||`, `&` or a newline.
    pub has_list: bool,
    /// The plain commands this line is made of, in order: every word is
    /// literal text, the only operators are `|`, `&&`, `||`, `;` and
    /// newlines, and redirections cannot write a file. Empty when the line
    /// contains anything else (substitution, expansion, a file redirect, a
    /// background job, grouping, a comment) or does not lex.
    ///
    /// This is the only view of a command that is safe to reason about
    /// argument by argument, so `plain` matchers read it instead of
    /// `program`/`args`.
    pub commands: Vec<PlainCommand>,
    /// Every `<` redirection target of the line as the shell reads it, after
    /// quote removal. The engine checks these, never `raw`.
    pub read_redirects: Vec<ReadRedirect>,
}

/// The target of a `<` redirection. See [`CommandFacts::read_redirects`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRedirect {
    pub path: String,
    /// The word starts with an unquoted `~`, which the shell expands.
    pub tilde: bool,
}

/// One command of a line made only of plain commands. See
/// [`CommandFacts::commands`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlainCommand {
    pub program: String,
    pub args: Vec<String>,
    /// An unquoted glob among the arguments: the shell may replace it with
    /// file names, so the real arguments are unknown.
    pub has_glob: bool,
}

impl CommandFacts {
    /// Facts for one plain command of a longer line, as if it had been the
    /// whole line. Lets a classifier judge each command of `a && b | c` on
    /// its own.
    pub fn for_plain(command: PlainCommand) -> Self {
        let mut raw = command.program.clone();
        for arg in &command.args {
            raw.push(' ');
            raw.push_str(arg);
        }
        CommandFacts {
            raw,
            parse_state: ShellParseState::Simple,
            program: Some(command.program.clone()),
            args: command.args.clone(),
            has_pipe: false,
            has_redirect: false,
            has_subshell: false,
            has_glob: command.has_glob,
            classified: false,
            has_list: false,
            commands: vec![command],
            read_redirects: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellParseState {
    Simple,
    Compound,
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceFacts {
    pub kind: ResourceKind,
    pub access: ResourceAccess,
    pub raw: String,
    pub canonical: Option<PathBuf>,
    pub inside_workspace: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Path,
    Command,
    Url,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceAccess {
    Read,
    Write,
    Execute,
    Delete,
    Unknown,
}

fn tool_category_to_permission(category: ToolCategory) -> PermissionCategory {
    match category {
        ToolCategory::Read => PermissionCategory::Read,
        ToolCategory::Write => PermissionCategory::Write,
        ToolCategory::Execute => PermissionCategory::Execute,
        ToolCategory::Network => PermissionCategory::Network,
        ToolCategory::Other => PermissionCategory::Other,
    }
}

fn category_tag(category: PermissionCategory) -> &'static str {
    match category {
        PermissionCategory::Read => "category.read",
        PermissionCategory::Write => "category.write",
        PermissionCategory::Execute => "category.execute",
        PermissionCategory::Network => "category.network",
        PermissionCategory::Spawn => "category.spawn",
        PermissionCategory::Other => "category.other",
        PermissionCategory::PathScope => "category.path_scope",
    }
}

fn parse_resource_access(raw: &str) -> ResourceAccess {
    match raw {
        "read" => ResourceAccess::Read,
        "write" => ResourceAccess::Write,
        "execute" => ResourceAccess::Execute,
        "delete" => ResourceAccess::Delete,
        _ => ResourceAccess::Unknown,
    }
}

/// Build a `PermissionRequest` from a tool descriptor and its arguments.
///
/// `scope` is the session's workspace roots: a shell call that re-roots
/// itself into them (see [`SHELL_CD_INSIDE_TAG`]) is classified there, so a
/// caller that knows no roots passes `ScopeRoots::new(cwd, &[], None)` and
/// the call stays unclassified past the working directory.
///
/// Performs no I/O on file contents — only canonicalizes paths to derive
/// scope facts. A path that does not exist yet resolves the way the file
/// tools resolve it (its deepest existing ancestor, then the rest). One that
/// cannot resolve (a dangling symlink) has `canonical` left `None` and
/// `inside_workspace` `false`; downstream Lua rules decide the policy.
pub fn build_permission_request(
    session_id: &str,
    mode: &str,
    descriptor: &ToolDescriptor,
    args: &serde_json::Value,
    cwd: &std::path::Path,
    scope: &crate::scope::ScopeRoots,
) -> anyhow::Result<PermissionRequest> {
    let category = tool_category_to_permission(descriptor.permission.category);

    let mut tags = vec![
        format!("tool.{}", descriptor.name),
        category_tag(category).to_string(),
    ];
    // Discovery only returns the host-built skill catalog. Loading a named
    // skill is distinct: its instructions are untrusted input to the agent and
    // remain subject to the mode's ordinary policy.
    if descriptor.name == "use_skill"
        && args
            .get("skill")
            .and_then(|value| value.as_str())
            .is_none_or(str::is_empty)
    {
        tags.push("tool.use_skill.list".to_string());
    }

    let mut command: Option<CommandFacts> = None;
    let mut resources: Vec<ResourceFacts> = Vec::new();
    // A `workdir` inside the workspace roots: the whole line is re-rooted
    // there once the command facts exist.
    let mut workdir_root: Option<PathBuf> = None;

    // Canonicalize cwd once so `inside_workspace` checks compare canonical
    // paths against a canonical cwd. Without this, symlinked components in
    // cwd (e.g. macOS /tmp -> /private/tmp, a symlinked $HOME) make every
    // in-scope resource look outside the workspace.
    let cwd_canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let mut shell_param_seen = false;
    for spec in &descriptor.permission.params {
        match spec {
            PermissionParamSpec::ShellCommand { name } => {
                if shell_param_seen {
                    tracing::warn!(
                        tool = %descriptor.name,
                        param = %name,
                        "tool declared multiple shell command params; using the first"
                    );
                    continue;
                }
                shell_param_seen = true;
                if let Some(raw) = args.get(name).and_then(|v| v.as_str()) {
                    command = Some(analyze_shell_command(raw));
                }
            }
            PermissionParamSpec::ShellWorkdir { name } => {
                match workdir_of(args.get(name), cwd, &cwd_canonical, scope) {
                    Workdir::Cwd => {}
                    Workdir::Elsewhere => tags.push(SHELL_WORKDIR_TAG.to_string()),
                    Workdir::InsideRoots(dir) => {
                        tags.push(SHELL_WORKDIR_TAG.to_string());
                        tags.push(SHELL_CD_INSIDE_TAG.to_string());
                        workdir_root = Some(dir);
                    }
                }
            }
            // A tool of an MCP server: rules reach it by server without
            // parsing the tool name. The tags past those two are the host's
            // (trusted annotations), never the server's own say.
            PermissionParamSpec::Mcp {
                server,
                tags: extra,
                ..
            } => {
                tags.push("mcp".to_string());
                tags.push(format!("mcp.server.{server}"));
                tags.extend(extra.iter().cloned());
            }
            // The program and arguments the tool starts, with no shell
            // between: the words are exactly what the process gets.
            PermissionParamSpec::Process {
                program,
                args: words,
            } => {
                if command.is_none() {
                    command = Some(CommandFacts::for_plain(PlainCommand {
                        program: program.clone(),
                        args: words.clone(),
                        has_glob: false,
                    }));
                }
            }
            PermissionParamSpec::Tags { tags: extra } => tags.extend(extra.iter().cloned()),
            // Decided by the gate, after the rules had their say.
            PermissionParamSpec::DefaultEffect { .. } => {}
            PermissionParamSpec::Path { name, access } => {
                let raw = match args.get(name).and_then(|v| v.as_str()) {
                    Some(s) => s.to_string(),
                    None => continue,
                };
                let access_kind = parse_resource_access(access);
                let canonical = canonicalize_lenient(&absolute(&raw, cwd));
                let inside_workspace = canonical
                    .as_ref()
                    .map(|c| scope::path_inside(c, &cwd_canonical))
                    .unwrap_or(false);
                resources.push(ResourceFacts {
                    kind: ResourceKind::Path,
                    access: access_kind,
                    raw,
                    canonical,
                    inside_workspace,
                });
            }
            PermissionParamSpec::Url { name } => {
                let Some(raw) = args.get(name).and_then(|v| v.as_str()) else {
                    continue;
                };
                resources.push(ResourceFacts {
                    kind: ResourceKind::Url,
                    access: ResourceAccess::Read,
                    raw: raw.to_string(),
                    canonical: None,
                    inside_workspace: false,
                });
            }
        }
    }

    let cwd_facts = CwdFacts {
        raw: cwd.to_path_buf(),
        canonical: cwd_canonical.clone(),
        // The cwd is the workspace root, so it is inside the workspace by
        // definition. There is no separate anchor to derive this from; if one
        // is ever introduced, compute it here via
        // `scope::path_inside(&cwd_canonical, &workspace_root)`.
        inside_workspace: true,
    };

    // A `workdir` inside the roots re-roots the whole line: the classifiers
    // judge the command where it runs. A leading `cd` into the roots does the
    // same for a call with no `workdir` of its own. The two never stack: with
    // a `workdir`, a leading `cd` stays part of the line — it names a
    // directory the workdir makes no promises about, so no classifier vouches
    // for what follows it.
    let mut reroot = None;
    if let Some(dir) = workdir_root {
        reroot = Some(ShellReroot {
            dir,
            facts: command.clone().unwrap_or_else(no_command),
        });
    } else if !tags.iter().any(|tag| tag == SHELL_WORKDIR_TAG)
        && let Some((dir, tail)) = command
            .as_ref()
            .map(|facts| facts.raw.as_str())
            .and_then(crate::permissions::shell::split_leading_cd)
        && let Some(canonical) = canonicalize_lenient(&absolute(&dir, cwd))
        && scope.allows(&canonical, PathAccess::Read)
    {
        tags.push(SHELL_CD_INSIDE_TAG.to_string());
        reroot = Some(ShellReroot {
            dir: canonical,
            facts: analyze_shell_command(&tail),
        });
    }

    Ok(PermissionRequest {
        session_id: session_id.to_string(),
        mode: mode.to_string(),
        tool: ToolName::from_str(&descriptor.name),
        category,
        cwd: cwd_facts,
        command,
        resources,
        tags,
        reroot,
    })
}

/// Facts for a line nobody can read: no command, nothing to match.
fn no_command() -> CommandFacts {
    CommandFacts {
        raw: String::new(),
        parse_state: ShellParseState::Invalid,
        program: None,
        args: Vec::new(),
        has_pipe: false,
        has_redirect: false,
        has_subshell: false,
        has_glob: false,
        classified: false,
        has_list: false,
        commands: Vec::new(),
        read_redirects: Vec::new(),
    }
}

/// Where a shell call's `workdir` argument runs it.
enum Workdir {
    /// Absent, empty or the working directory itself.
    Cwd,
    /// A directory inside the workspace roots, canonical.
    InsideRoots(PathBuf),
    /// Somewhere else, or a directory that does not resolve.
    Elsewhere,
}

/// Resolve a directory argument the way the shell tool does (`~`, relative to
/// `cwd`, symlinks), so the request and the run agree, and place it against
/// the workspace roots. A value the tool would ignore (absent, empty, not a
/// string) is the working directory. A directory that does not resolve is
/// elsewhere: the tool refuses it, and the request must not claim more than
/// it knows.
fn workdir_of(
    value: Option<&serde_json::Value>,
    cwd: &std::path::Path,
    cwd_canonical: &std::path::Path,
    scope: &crate::scope::ScopeRoots,
) -> Workdir {
    let Some(raw) = value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    else {
        return Workdir::Cwd;
    };
    match std::fs::canonicalize(crate::scope::absolute(raw, cwd)) {
        Ok(dir) if dir == cwd_canonical => Workdir::Cwd,
        Ok(dir) if scope.allows(&dir, PathAccess::Read) => Workdir::InsideRoots(dir),
        Ok(_) | Err(_) => Workdir::Elsewhere,
    }
}

/// Build the request that asks whether `via` may reach the directory in
/// `need`, outside the session's workspace roots.
///
/// It is its own request, under the tool name [`PATH_SCOPE_TOOL`] and the
/// category `category.path_scope`. Tags: `tool.path_scope`, `access.read` or
/// `access.write`, and `via.<tool>` for the tool that made the call. The one
/// resource is the directory, so a standing allow can name it.
pub fn build_scope_request(
    session_id: &str,
    mode: &str,
    via: &ToolName,
    need: &ScopeNeed,
    cwd: &std::path::Path,
) -> PermissionRequest {
    let access = match need.access {
        PathAccess::Read => ResourceAccess::Read,
        PathAccess::Write => ResourceAccess::Write,
    };
    let cwd_canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    PermissionRequest {
        session_id: session_id.to_string(),
        mode: mode.to_string(),
        tool: ToolName::from_str(PATH_SCOPE_TOOL),
        category: PermissionCategory::PathScope,
        cwd: CwdFacts {
            raw: cwd.to_path_buf(),
            canonical: cwd_canonical,
            inside_workspace: true,
        },
        command: None,
        resources: vec![ResourceFacts {
            kind: ResourceKind::Path,
            access,
            raw: need.path.clone(),
            canonical: Some(need.dir.clone()),
            inside_workspace: false,
        }],
        tags: vec![
            format!("tool.{PATH_SCOPE_TOOL}"),
            category_tag(PermissionCategory::PathScope).to_string(),
            format!("access.{}", need.access.as_str()),
            format!("via.{via}"),
        ],
        reroot: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;
    use crate::read_file::ReadFileTool;
    use crate::shell::ShellTool;
    use serde_json::json;

    /// `build_permission_request` with a bare scope: the working directory
    /// and no other root. Tests that need roots call the real one.
    fn build(
        session_id: &str,
        mode: &str,
        descriptor: &rb_schema::tool::ToolDescriptor,
        args: &serde_json::Value,
        cwd: &std::path::Path,
    ) -> anyhow::Result<PermissionRequest> {
        build_permission_request(
            session_id,
            mode,
            descriptor,
            args,
            cwd,
            &crate::scope::ScopeRoots::new(cwd, &[], None),
        )
    }

    #[test]
    fn a_shell_call_is_tagged_when_its_workdir_is_not_the_cwd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let shell = ShellTool::new();
        let tagged = |args: serde_json::Value| {
            build("s", "regular", shell.descriptor(), &args, dir.path())
                .expect("request")
                .tags
                .iter()
                .any(|tag| tag == SHELL_WORKDIR_TAG)
        };
        assert!(!tagged(json!({ "command": "ls" })));
        assert!(!tagged(json!({ "command": "ls", "workdir": " " })));
        assert!(!tagged(json!({ "command": "ls", "workdir": "." })));
        assert!(!tagged(json!({ "command": "ls", "workdir": "sub/.." })));
        assert!(!tagged(json!({ "command": "ls", "workdir": 7 })));
        assert!(tagged(json!({ "command": "ls", "workdir": "sub" })));
        assert!(tagged(json!({ "command": "ls", "workdir": sub })));
        assert!(tagged(json!({ "command": "ls", "workdir": "gone" })));
    }

    #[test]
    fn a_symlink_to_the_cwd_is_not_another_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cwd = dir.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        std::os::unix::fs::symlink(&cwd, dir.path().join("alias")).unwrap();
        let shell = ShellTool::new();
        let request = build(
            "s",
            "regular",
            shell.descriptor(),
            &json!({ "command": "ls", "workdir": "../alias" }),
            &cwd,
        )
        .expect("request");
        assert!(!request.tags.iter().any(|tag| tag == SHELL_WORKDIR_TAG));
    }

    #[test]
    fn cwd_is_its_own_workspace_root() {
        // The session cwd is the workspace root, so `inside_workspace` is true
        // by definition and `canonical` is (trivially) inside itself. This
        // guards the invariant that `request.rs` documents and that the
        // (now-removed) `cwd_inside` matcher branch relied on.
        let tool = ReadFileTool::new();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        let args = json!({ "path": "Cargo.toml" });

        let req = build("session-1", "regular", descriptor, &args, &cwd)
            .expect("build_permission_request");

        assert!(req.cwd.inside_workspace);
        assert!(scope::path_inside(&req.cwd.canonical, &req.cwd.canonical));
    }

    #[test]
    fn read_file_request_has_path_resource_and_tags() {
        let tool = ReadFileTool::new();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        let args = json!({ "path": "Cargo.toml" });

        let req = build("session-1", "regular", descriptor, &args, &cwd)
            .expect("build_permission_request");

        assert_eq!(req.tool, ToolName::ReadFile);
        assert_eq!(req.category, PermissionCategory::Read);
        assert!(req.tags.iter().any(|t| t == "tool.read_file"));
        assert!(req.tags.iter().any(|t| t == "category.read"));
        assert!(req.command.is_none());
        assert_eq!(req.resources.len(), 1);
        let resource = &req.resources[0];
        assert_eq!(resource.kind, ResourceKind::Path);
        assert_eq!(resource.access, ResourceAccess::Read);
        assert_eq!(resource.raw, "Cargo.toml");
    }

    #[cfg(unix)]
    #[test]
    fn path_inside_workspace_true_for_symlinked_cwd() {
        // cwd with a symlinked component (e.g. macOS /tmp -> /private/tmp)
        // must not cause an in-scope resource to read as outside the
        // workspace. The check canonicalizes cwd before comparing.
        let tool = ReadFileTool::new();
        let descriptor = tool.descriptor();

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real");
        std::fs::create_dir(&real_dir).expect("create real dir");
        std::fs::write(real_dir.join("file.txt"), "x").expect("write file");
        let link_dir = tmp.path().join("link");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("symlink");

        let args = json!({ "path": "file.txt" });
        let req = build("session-1", "regular", descriptor, &args, &link_dir)
            .expect("build_permission_request");

        assert_eq!(req.resources.len(), 1);
        assert!(
            req.resources[0].inside_workspace,
            "in-scope path under symlinked cwd should be inside_workspace"
        );
    }

    #[test]
    fn shell_request_extracts_command_facts_simple() {
        let tool = ShellTool::new();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        let args = json!({ "command": "cargo test --workspace" });

        let req = build("session-1", "regular", descriptor, &args, &cwd)
            .expect("build_permission_request");

        assert_eq!(req.tool, ToolName::Shell);
        assert_eq!(req.category, PermissionCategory::Execute);
        assert!(req.tags.iter().any(|t| t == "tool.shell"));
        assert!(req.tags.iter().any(|t| t == "category.execute"));
        let cmd = req.command.as_ref().expect("command facts present");
        assert_eq!(cmd.program.as_deref(), Some("cargo"));
        assert_eq!(cmd.args, vec!["test", "--workspace"]);
        assert!(req.resources.is_empty());
    }

    #[test]
    fn write_file_request_has_write_category_and_resource() {
        use crate::write_file::WriteFileTool;

        let tool = WriteFileTool::default();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        let args = json!({ "path": "out.txt", "content": "hi" });

        let req = build("session-1", "regular", descriptor, &args, &cwd).expect("build");

        assert_eq!(req.category, PermissionCategory::Write);
        assert!(req.tags.iter().any(|t| t == "category.write"));
        assert_eq!(req.resources.len(), 1);
        assert_eq!(req.resources[0].access, ResourceAccess::Write);
    }

    #[test]
    fn a_path_that_does_not_exist_yet_resolves_like_the_file_tools() {
        use crate::write_file::WriteFileTool;

        let dir = tempfile::tempdir().expect("tempdir");
        let tool = WriteFileTool::default();
        let args = json!({ "path": "new/dir/file.txt", "content": "x" });

        let req =
            build("session-1", "regular", tool.descriptor(), &args, dir.path()).expect("build");

        let resource = &req.resources[0];
        let root = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(resource.canonical, Some(root.join("new/dir/file.txt")));
        assert!(resource.inside_workspace);
    }

    #[test]
    fn missing_path_arg_produces_empty_resources() {
        use crate::write_file::WriteFileTool;

        let tool = WriteFileTool::default();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        // args is missing the "path" key
        let args = json!({ "content": "hi" });

        let req = build("session-1", "regular", descriptor, &args, &cwd).expect("build");

        assert!(req.resources.is_empty());
    }

    #[test]
    fn shell_with_empty_command_yields_invalid_parse_state() {
        let tool = ShellTool::new();
        let descriptor = tool.descriptor();
        let cwd = std::env::current_dir().expect("cwd");
        let args = json!({ "command": "" });

        let req = build("session-1", "regular", descriptor, &args, &cwd).expect("build");

        let cmd = req.command.as_ref().expect("command present");
        assert_eq!(cmd.parse_state, ShellParseState::Invalid);
    }

    #[test]
    fn only_use_skill_discovery_gets_the_host_list_tag() {
        let descriptor = ToolDescriptor {
            name: "use_skill".into(),
            description: "skills".into(),
            input_schema: serde_json::json!({"type": "object"}),
            category: ToolCategory::Read,
            permission: rb_schema::tool::ToolPermissionSpec {
                category: ToolCategory::Read,
                params: Vec::new(),
            },
            concurrency: rb_schema::tool::Concurrency::Exclusive,
        };
        let cwd = std::env::current_dir().unwrap();
        for args in [json!({}), json!({"skill": ""}), json!({"args": "ignored"})] {
            let req = build("s", "auto", &descriptor, &args, &cwd).unwrap();
            assert!(req.tags.iter().any(|tag| tag == "tool.use_skill.list"));
        }
        let req = build("s", "auto", &descriptor, &json!({"skill": "review"}), &cwd).unwrap();
        assert!(!req.tags.iter().any(|tag| tag == "tool.use_skill.list"));
    }

    /// Every tag the host states is in one of [`HOST_TAG_FAMILIES`], which
    /// keep a plugin from owning it by its name.
    #[test]
    fn the_host_tags_only_in_its_own_families() {
        let cwd = std::env::current_dir().expect("cwd");
        let shell = ShellTool::new();
        let args = json!({ "command": "ls", "workdir": "/" });
        let mut tags = build("s", "regular", shell.descriptor(), &args, &cwd)
            .expect("build")
            .tags;
        assert!(tags.iter().any(|t| t == SHELL_WORKDIR_TAG), "{tags:?}");
        let need = ScopeNeed {
            dir: "/etc".into(),
            access: PathAccess::Write,
            path: "/etc/hosts".to_string(),
        };
        tags.extend(
            build_scope_request(
                "s",
                "regular",
                &ToolName::from_str("write_file"),
                &need,
                &cwd,
            )
            .tags,
        );
        for category in [
            PermissionCategory::Read,
            PermissionCategory::Write,
            PermissionCategory::Execute,
            PermissionCategory::Network,
            PermissionCategory::Spawn,
            PermissionCategory::PathScope,
        ] {
            tags.push(category_tag(category).to_string());
        }
        tags.push(crate::plan::PLAN_FILE_TAG.to_string());
        tags.push("mcp.server.docs".to_string());
        for tag in &tags {
            let family = tag_family(tag).expect("a family");
            assert!(HOST_TAG_FAMILIES.contains(&family), "{tag}");
        }
    }

    #[test]
    fn a_process_tool_gives_its_program_and_arguments_as_command_facts_and_its_tags() {
        let descriptor = ToolDescriptor {
            name: "meta".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}),
            category: ToolCategory::Other,
            permission: rb_schema::tool::ToolPermissionSpec {
                category: ToolCategory::Other,
                params: vec![
                    PermissionParamSpec::Process {
                        program: "git".into(),
                        // Words a shell would split or expand are plain text
                        // here: nothing runs through a shell.
                        args: vec!["log".into(), "a b; rm -rf *".into()],
                    },
                    PermissionParamSpec::Tags {
                        tags: vec!["tool:plugin".into(), "plugin:git".into()],
                    },
                ],
            },
            concurrency: rb_schema::tool::Concurrency::Exclusive,
        };
        let dir = tempfile::tempdir().expect("dir");
        let request = build(
            "s",
            "regular",
            &descriptor,
            &serde_json::json!({}),
            dir.path(),
        )
        .expect("request");
        let command = request.command.expect("command facts");
        assert_eq!(command.program.as_deref(), Some("git"));
        assert_eq!(command.args, ["log", "a b; rm -rf *"]);
        assert_eq!(command.parse_state, ShellParseState::Simple);
        assert!(!command.has_list && !command.has_pipe && !command.has_glob);
        assert_eq!(command.commands.len(), 1);
        assert_eq!(request.category, PermissionCategory::Other);
        for tag in ["tool.meta", "category.other", "tool:plugin", "plugin:git"] {
            assert!(request.tags.iter().any(|t| t == tag), "{tag}");
        }
    }
    // ── Re-rooting a shell call into the workspace roots ────────────────────

    /// A tree with a working directory, a `crates/x` under it and an `other`
    /// directory beside it, all canonical.
    fn tree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical base");
        let cwd = base.join("work");
        std::fs::create_dir_all(cwd.join("crates/x")).expect("tree");
        std::fs::create_dir(base.join("other")).expect("tree");
        (dir, cwd, base.join("other"))
    }

    fn root_spec(path: &std::path::Path) -> crate::scope::WorkspaceRoot {
        crate::scope::WorkspaceRoot {
            path: path.to_string_lossy().into_owned(),
            access: crate::scope::RootAccess::Read,
        }
    }

    fn shell_request(
        cwd: &std::path::Path,
        scope: &crate::scope::ScopeRoots,
        args: serde_json::Value,
    ) -> PermissionRequest {
        build_permission_request(
            "s",
            "regular",
            ShellTool::new().descriptor(),
            &args,
            cwd,
            scope,
        )
        .expect("request")
    }

    #[test]
    fn a_leading_cd_into_the_workspace_re_roots_the_rest_of_the_line() {
        let (_dir, cwd, _other) = tree();
        let scope = crate::scope::ScopeRoots::new(&cwd, &[], None);
        let request = shell_request(
            &cwd,
            &scope,
            json!({ "command": "cd crates/x && git log -1" }),
        );
        assert!(
            request.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
            "{:?}",
            request.tags
        );
        let reroot = request.reroot.expect("the line is re-rooted");
        assert_eq!(reroot.dir, cwd.join("crates/x"));
        assert_eq!(reroot.facts.program.as_deref(), Some("git"));
        assert_eq!(reroot.facts.args, vec!["log", "-1"]);
        // The command facts keep the whole line, so a config rule or a
        // standing approval still reads what was typed.
        assert_eq!(
            request.command.as_ref().expect("command facts").raw,
            "cd crates/x && git log -1"
        );
        // The working directory is itself a root.
        let request = shell_request(&cwd, &scope, json!({ "command": "cd . && ls" }));
        assert_eq!(request.reroot.expect("re-rooted").dir, cwd);
    }

    #[test]
    fn a_cd_that_leaves_the_workspace_stays_whole() {
        let (_dir, cwd, other) = tree();
        let scope = crate::scope::ScopeRoots::new(&cwd, &[], None);
        for command in ["cd /etc && ls", "cd .. && ls"] {
            let request = shell_request(&cwd, &scope, json!({ "command": command }));
            assert!(
                !request.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
                "{command}"
            );
            assert!(request.reroot.is_none(), "{command}");
        }
        // A directory that does not exist yet is still inside the roots:
        // it is completed lexically, and the `cd` fails before anything runs.
        let request = shell_request(&cwd, &scope, json!({ "command": "cd missing-dir && ls" }));
        assert!(
            request.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
            "a missing directory inside the workspace still re-roots"
        );
        // A symlink inside the workspace that leads out of it.
        std::os::unix::fs::symlink(&other, cwd.join("out-link")).expect("symlink");
        let request = shell_request(&cwd, &scope, json!({ "command": "cd out-link && ls" }));
        assert!(
            !request.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
            "a symlink out of the workspace is not classified"
        );
        assert!(request.reroot.is_none());
    }

    #[test]
    fn an_added_root_admits_a_cd_into_it() {
        let (_dir, cwd, other) = tree();
        let scope = crate::scope::ScopeRoots::new(&cwd, &[root_spec(&other)], None);
        let request = shell_request(&cwd, &scope, json!({ "command": "cd ../other && ls" }));
        assert!(
            request.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
            "{:?}",
            request.tags
        );
        assert_eq!(request.reroot.expect("re-rooted").dir, other);
    }

    #[test]
    fn a_workdir_inside_the_roots_re_roots_the_whole_line() {
        let (_dir, cwd, other) = tree();
        let scope = crate::scope::ScopeRoots::new(&cwd, &[], None);

        let re_rooted = shell_request(
            &cwd,
            &scope,
            json!({ "command": "git log", "workdir": "crates/x" }),
        );
        assert!(re_rooted.tags.iter().any(|tag| tag == SHELL_WORKDIR_TAG));
        assert!(re_rooted.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG));
        let reroot = re_rooted.reroot.expect("re-rooted");
        assert_eq!(reroot.dir, cwd.join("crates/x"));
        assert_eq!(reroot.facts.program.as_deref(), Some("git"));

        // A leading `cd` under a workdir is not re-rooted away: the line
        // keeps it, and no classifier vouches for what follows.
        let cd_along = shell_request(
            &cwd,
            &scope,
            json!({ "command": "cd .. && ls", "workdir": "crates/x" }),
        );
        let reroot = cd_along.reroot.expect("re-rooted by the workdir");
        assert_eq!(reroot.facts.program.as_deref(), Some("cd"));

        // A workdir outside the roots keeps the call unclassified.
        for workdir in [other.to_string_lossy().into_owned(), "gone".to_string()] {
            let elsewhere = shell_request(
                &cwd,
                &scope,
                json!({ "command": "git log", "workdir": workdir }),
            );
            assert!(elsewhere.tags.iter().any(|tag| tag == SHELL_WORKDIR_TAG));
            assert!(
                !elsewhere.tags.iter().any(|tag| tag == SHELL_CD_INSIDE_TAG),
                "{workdir}"
            );
            assert!(elsewhere.reroot.is_none(), "{workdir}");
        }
    }
}
