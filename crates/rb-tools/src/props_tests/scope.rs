//! Property tests for workspace path resolution. A temp tree holds the
//! working directory, two extra roots, a sibling that shares the working
//! directory's name as a prefix, a directory outside every root, and symlinks
//! of every kind between them. No path string may resolve to a place outside
//! the roots.

use crate::Tool;
use crate::edit_file::EditFileTool;
use crate::read_file::ReadFileTool;
use crate::scope::{self, PathAccess, RootAccess, ScopeRoots, WorkspaceRoot};
use proptest::prelude::*;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// The tree, with every path in it canonical.
struct Tree {
    _dir: tempfile::TempDir,
    base: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical temp dir");
        for path in ["work/sub/deep", "work_evil", "extra", "ro", "outside"] {
            std::fs::create_dir_all(base.join(path)).expect("mkdir");
        }
        for path in [
            "work/file.txt",
            "work/sub/deep/file.txt",
            "work_evil/secret.txt",
            "extra/file.txt",
            "ro/file.txt",
            "outside/secret.txt",
        ] {
            std::fs::write(base.join(path), "x").expect("seed");
        }
        let abs_outside = base.join("outside");
        let links: [(&str, PathBuf); 14] = [
            ("work/in_link", "sub".into()),
            ("work/out_link", "../outside".into()),
            ("work/up_link", "..".into()),
            ("work/abs_link", abs_outside.clone()),
            ("work/to_extra", "../extra".into()),
            ("work/to_ro", "../ro".into()),
            ("work/to_evil", "../work_evil".into()),
            ("work/dangling", "../nowhere".into()),
            ("work/loop_a", "loop_b".into()),
            ("work/loop_b", "loop_a".into()),
            ("work/chain", "out_link".into()),
            ("work/sub/link_up", "../../outside".into()),
            ("work/sub/back", "..".into()),
            ("extra/back", "../work".into()),
        ];
        for (at, target) in links {
            symlink(target, base.join(at)).expect("symlink");
        }
        symlink("work", base.join("cwd_link")).expect("symlink");
        symlink("../outside/secret.txt", base.join("work/file_link")).expect("symlink");
        Self { _dir: dir, base }
    }

    fn cwd(&self, through_link: bool) -> PathBuf {
        self.base
            .join(if through_link { "cwd_link" } else { "work" })
    }

    fn roots(&self) -> ScopeRoots {
        let root = |name: &str, access| WorkspaceRoot {
            path: self.base.join(name).display().to_string(),
            access,
        };
        ScopeRoots::new(
            &self.cwd(false),
            &[
                root("extra", RootAccess::ReadWrite),
                root("ro", RootAccess::Read),
            ],
            None,
        )
    }

    /// The places a canonical path may be in for `access`.
    fn allowed(&self, access: PathAccess) -> Vec<PathBuf> {
        let mut allowed = vec![self.base.join("work"), self.base.join("extra")];
        if access == PathAccess::Read {
            allowed.push(self.base.join("ro"));
        }
        allowed
    }

    fn is_inside(&self, path: &Path, access: PathAccess) -> bool {
        self.allowed(access)
            .iter()
            .any(|root| path.starts_with(root))
    }
}

/// Names a path may be made of: real and linked directories and files, ones
/// that do not exist, `.` and `..`, and an empty part (a doubled slash).
const NAMES: &[&str] = &[
    "sub",
    "deep",
    "file.txt",
    "in_link",
    "out_link",
    "up_link",
    "abs_link",
    "to_extra",
    "to_ro",
    "to_evil",
    "dangling",
    "loop_a",
    "chain",
    "link_up",
    "back",
    "file_link",
    "work",
    "work_evil",
    "extra",
    "ro",
    "outside",
    "secret.txt",
    "cwd_link",
    "missing",
    "new.txt",
    ".",
    "..",
    "..",
    "..",
    "",
];

/// Paths that exist in the tree and go through its links, in and out. Random
/// names alone rarely name a place that exists, and these are the cases that
/// can escape.
const WALKS: &[&str] = &[
    "sub/deep/file.txt",
    "in_link/deep/file.txt",
    "out_link/secret.txt",
    "up_link/outside/secret.txt",
    "up_link/work_evil/secret.txt",
    "abs_link/secret.txt",
    "to_extra/file.txt",
    "to_ro/file.txt",
    "to_evil/secret.txt",
    "chain/secret.txt",
    "file_link",
    "sub/link_up/secret.txt",
    "sub/back/file.txt",
    "../extra/file.txt",
    "../ro/file.txt",
    "../outside/secret.txt",
    "../work_evil/secret.txt",
    "../work/sub",
    "to_extra/back/sub/deep",
    "in_link/../file.txt",
    "sub/../../outside/secret.txt",
    "../cwd_link/file.txt",
    "to_extra/../outside",
    "out_link/..",
];

fn parts() -> impl Strategy<Value = Vec<&'static str>> {
    prop_oneof![
        2 => prop::sample::select(WALKS).prop_map(|walk| walk.split('/').collect()),
        3 => prop::collection::vec(prop::sample::select(NAMES), 1..7),
    ]
}

fn raw_path() -> impl Strategy<Value = String> {
    (
        parts(),
        // A detour spliced in at some point: a no-op, or a step down and back.
        prop::option::weighted(0.25, (any::<usize>(), prop::sample::select(NAMES))),
        // Relative to the working directory, absolute from the tree's base,
        // or absolute from the working directory.
        0..3usize,
        prop::bool::weighted(0.15),
        0..3usize,
    )
        .prop_map(|(mut parts, detour, anchor, trailing_slash, pad)| {
            if let Some((at, name)) = detour {
                let at = at % (parts.len() + 1);
                parts.splice(at..at, [name, ".."]);
            }
            let mut raw = parts.join("/");
            if trailing_slash {
                raw.push('/');
            }
            let raw = match anchor {
                0 => raw,
                1 => format!("{{base}}/{raw}"),
                _ => format!("{{base}}/work/{raw}"),
            };
            // Whitespace around the path, which the tools trim.
            match pad {
                1 => format!(" {raw}"),
                2 => format!("{raw}\t"),
                _ => raw,
            }
        })
}

fn expand(raw: &str, tree: &Tree) -> String {
    raw.replace("{base}", &tree.base.display().to_string())
}

fn access() -> impl Strategy<Value = PathAccess> {
    prop_oneof![Just(PathAccess::Read), Just(PathAccess::Write)]
}

fn is_canonical(path: &Path) -> bool {
    std::fs::canonicalize(path).is_ok_and(|real| real == path)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// A path that resolves is canonical and inside the working directory or
    /// a root that allows the access.
    #[test]
    fn resolve_existing_never_leaves_the_roots(
        raw in raw_path(),
        access in access(),
        through_link in any::<bool>(),
    ) {
        let tree = Tree::new();
        let raw = expand(&raw, &tree);
        let roots = tree.roots();
        let given = match access {
            PathAccess::Read => roots.read_roots(),
            PathAccess::Write => roots.write_roots(),
        };
        if let Ok(path) = scope::resolve_existing(&raw, &tree.cwd(through_link), given) {
            prop_assert!(is_canonical(&path), "{path:?} is not canonical");
            prop_assert!(
                tree.is_inside(&path, access),
                "{raw:?} resolved to {path:?}, outside the roots"
            );
        }
    }

    /// A write target's directory is canonical and inside. The file itself
    /// may be a symlink: `write_file` follows the link only after resolving
    /// it again, so that is the one way out.
    #[test]
    fn resolve_parent_keeps_the_directory_inside(
        raw in raw_path(),
        through_link in any::<bool>(),
    ) {
        let tree = Tree::new();
        let raw = expand(&raw, &tree);
        let roots = tree.roots();
        if let Ok(path) = scope::resolve_parent(&raw, &tree.cwd(through_link), roots.write_roots()) {
            let parent = path.parent().expect("a target has a directory");
            prop_assert!(is_canonical(parent), "{parent:?} is not canonical");
            prop_assert!(
                tree.is_inside(parent, PathAccess::Write),
                "{raw:?} gave a target in {parent:?}, outside the roots"
            );
            if let Ok(real) = std::fs::canonicalize(&path)
                && !tree.is_inside(&real, PathAccess::Write)
            {
                let link = path.symlink_metadata().is_ok_and(|meta| meta.is_symlink());
                prop_assert!(link, "{raw:?} reaches {real:?} without a final symlink");
            }
        }
    }

    /// The permission layer and the tool agree about an existing path: the
    /// gate asks about it exactly when the tool would refuse it.
    #[test]
    fn the_gate_asks_exactly_when_the_tool_refuses(
        raw in raw_path(),
        write in any::<bool>(),
        through_link in any::<bool>(),
    ) {
        let tree = Tree::new();
        let raw = expand(&raw, &tree);
        let cwd = tree.cwd(through_link);
        let roots = tree.roots();
        prop_assume!(!raw.trim().is_empty());
        let (edit, read) = (EditFileTool::new(), ReadFileTool::new());
        let (descriptor, given) = if write {
            (edit.descriptor(), roots.write_roots())
        } else {
            (read.descriptor(), roots.read_roots())
        };
        let args = serde_json::json!({ "path": raw });
        let needs = scope::scope_needs(descriptor, &args, &cwd, &roots);
        let resolved = scope::resolve_existing(&raw, &cwd, given);
        if std::fs::canonicalize(scope::absolute(&raw, &cwd)).is_ok() {
            prop_assert_eq!(
                needs.is_empty(),
                resolved.is_ok(),
                "{:?}: gate needs {:?}, tool says {:?}", raw, needs, resolved
            );
        }
    }
}
