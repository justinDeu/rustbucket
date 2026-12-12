pub mod arity;
pub mod constants;
pub mod decision;
pub mod engine;
pub mod matcher;
pub mod path_scope;
pub mod read_deny;
pub(crate) mod recursive_read;
pub mod registry;
pub mod request;
pub mod scope;
pub mod shell;
pub mod tool_name;
pub mod view;
pub mod writes;

pub use decision::{PermissionDecision, PermissionEffect, RuleDecision, combine_rule_decisions};
pub use engine::{AllowSource, PermissionEngine};
pub use matcher::{CommandMatcher, PathMatcher, RuleMatcher};
pub use read_deny::ReadDeny;
pub use registry::{
    CommandClassifier, ConfigRule, Decided, EntryKind, HOST_OWNER, ModeDecider, PermissionMode,
    PermissionRegistry, PermissionRule, RuleLayer,
};
pub use request::{
    CommandFacts, CwdFacts, HOST_TAG_FAMILIES, PATH_SENSITIVE_TAG, PermissionCategory,
    PermissionRequest, PlainCommand, ResourceAccess, ResourceFacts, ResourceKind,
    SHELL_CD_INSIDE_TAG, SHELL_WORKDIR_TAG, ShellParseState, ShellReroot, tag_family,
};
pub use scope::path_inside;
pub use shell::analyze_shell_command;
pub use tool_name::ToolName;
pub use writes::written_targets;
