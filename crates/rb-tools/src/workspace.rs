//! Where a workspace keeps its project configuration.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The project-level config directories that apply to `start_dir`, nearest
/// first: the `.rustbucket` of `start_dir`, then of each ancestor. The walk ends with
/// the first directory that holds a `.git` entry (a `.git` dir at a repo
/// root, or a `.git` file at a worktree root), with the home directory, or
/// with the filesystem root. A `.rustbucket` that another user owns, or that its
/// group or others can write, is left out: anyone can plant one in `/tmp`.
/// So is every `.rustbucket` of a directory that a user other than us or root can
/// write, present or not, since that user could create it, or a link in its
/// place, after the walk has looked. The directories are not checked for
/// existence.
///
/// Everything a project can configure (`init.lua`, `skills/`, the system
/// prompt files) is found through this one walk, so all of it has the same
/// scope.
pub fn project_config_dirs(start_dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    config_dirs_below(start_dir, home)
}

/// The project's one config layer: `.rustbucket/` of [`project_root`], when the walk
/// of [`project_config_dirs`] found it usable. An outer `.rustbucket/` never stacks
/// on it (overhaul decision 1).
pub fn project_config_dir(start_dir: &Path) -> Option<PathBuf> {
    let rustbucket = project_root(start_dir).join(".rustbucket");
    project_config_dirs(start_dir).find(|dir| *dir == rustbucket && dir.is_dir())
}

fn config_dirs_below(
    start_dir: &Path,
    home: Option<PathBuf>,
) -> impl Iterator<Item = PathBuf> + '_ {
    let mut next = Some(start_dir);
    std::iter::from_fn(move || {
        loop {
            let dir = next?;
            next = if dir.join(".git").exists() || home.as_deref() == Some(dir) {
                None
            } else {
                dir.parent()
            };
            let candidate = dir.join(".rustbucket");
            let held_safely = std::fs::metadata(dir).is_ok_and(|meta| only_we_change(&meta));
            match std::fs::metadata(&candidate) {
                Ok(meta) if !held_safely || !owned_by_us_alone(&meta) => {
                    tracing::warn!(
                        path = %candidate.display(),
                        "skipping a .rustbucket directory another user owns or can write"
                    );
                }
                Err(_) if !held_safely => {}
                _ => return Some(candidate),
            }
        }
    })
}

/// The project a working directory belongs to: the directory of the nearest
/// `.rustbucket/` that [`project_config_dirs`] accepts, else the root of the git work
/// tree, else the directory itself. State recorded per project (card
/// answers, MCP approvals) and the project config layer hang off this one
/// answer, so a `.rustbucket` that the config lookup refuses (another user owns it
/// or can write it) is no project here either. The walk ends where that one
/// does: at a git root, so a `.rustbucket` above a repository does not apply inside
/// it, and at the home directory, whose own `.rustbucket` counts. Worktrees are plain
/// clones: each has its own `.git` and so its own project.
pub fn project_root(cwd: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    project_root_below(cwd, home)
}

fn project_root_below(cwd: &Path, home: Option<PathBuf>) -> PathBuf {
    let with_rb = config_dirs_below(cwd, home.clone())
        .find(|candidate| candidate.is_dir())
        .and_then(|candidate| candidate.parent().map(Path::to_path_buf));
    if let Some(root) = with_rb {
        return root;
    }
    for dir in cwd.ancestors() {
        if dir.join(".git").exists() {
            return dir.to_path_buf();
        }
        if home.as_deref() == Some(dir) {
            break;
        }
    }
    cwd.to_path_buf()
}

/// The directory a card answer is recorded under for a session in `cwd`:
/// the project root, except where that root is the home directory. A `.rustbucket`
/// in `$HOME` makes it the project root of every directory under home that
/// no repository claims, and "allow for this project" in `~/scratch` would
/// then hold in every other one. There the answer belongs to `cwd` itself.
pub fn project_state_key(cwd: &Path) -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    project_state_key_below(cwd, home)
}

fn project_state_key_below(cwd: &Path, home: Option<PathBuf>) -> PathBuf {
    let root = project_root_below(cwd, home.clone());
    if home.as_deref() == Some(root.as_path()) && cwd != root {
        cwd.to_path_buf()
    } else {
        root
    }
}

/// `path` with every symlink followed, when that lands inside `dir`. A
/// repository can ship an instruction file that links to
/// `~/.aws/credentials`; read through the link, the secret would go to the
/// model. `None` for a path that leads out of `dir` or does not exist.
pub fn resolve_inside(path: &Path, dir: &Path) -> Option<PathBuf> {
    let resolved = path.canonicalize().ok()?;
    resolved
        .starts_with(dir.canonicalize().ok()?)
        .then_some(resolved)
}

/// Whether the project config lookup accepts the directory `name` inside
/// `dir`: it exists, only we own it and can write it, and only we or root
/// can change `dir`. The tripwire for an old project dir name asks it, so a
/// directory the lookup would skip blocks nothing.
pub fn config_dir_accepted(dir: &Path, name: &str) -> bool {
    let held_safely = std::fs::metadata(dir).is_ok_and(|meta| only_we_change(&meta));
    held_safely && std::fs::metadata(dir.join(name)).is_ok_and(|meta| owned_by_us_alone(&meta))
}

fn owned_by_us_alone(meta: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    owned_alone(meta.uid(), meta.mode(), unsafe { libc::geteuid() })
}

/// Whether a file with owner `uid` and `mode` belongs to `euid` and nobody
/// else can write it.
fn owned_alone(uid: u32, mode: u32, euid: u32) -> bool {
    uid == euid && mode & 0o022 == 0
}

/// Whether only we or root can add, remove or rename entries of a directory.
fn only_we_change(meta: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    only_changed_by(meta.uid(), meta.mode(), unsafe { libc::geteuid() })
}

/// Whether a directory with owner `uid` and `mode` can be changed only by
/// `euid` or root.
fn only_changed_by(uid: u32, mode: u32, euid: u32) -> bool {
    (uid == euid || uid == 0) && mode & 0o022 == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_walk_stops_at_the_home_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(home.join("scratch")).unwrap();
        for dir in [&home, &home.join("scratch")] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::create_dir(tmp.path().join(".rustbucket")).unwrap();

        let dirs: Vec<PathBuf> =
            config_dirs_below(&home.join("scratch"), Some(home.clone())).collect();

        assert_eq!(
            dirs,
            [home.join("scratch/.rustbucket"), home.join(".rustbucket")]
        );
    }

    #[test]
    fn the_project_layer_is_the_nearest_rb_that_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let sub = repo.join("pkg/src");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        for dir in [&repo, &repo.join("pkg"), &sub] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(project_config_dir(&sub), None);
        std::fs::create_dir(repo.join(".rustbucket")).unwrap();
        std::fs::set_permissions(
            repo.join(".rustbucket"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(project_config_dir(&sub), Some(repo.join(".rustbucket")));
        std::fs::create_dir(repo.join("pkg/.rustbucket")).unwrap();
        std::fs::set_permissions(
            repo.join("pkg/.rustbucket"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(project_config_dir(&sub), Some(repo.join("pkg/.rustbucket")));
    }

    #[test]
    fn a_rb_others_can_write_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::set_permissions(&project, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(project.join(".rustbucket")).unwrap();
        for mode in [0o777, 0o775, 0o757] {
            std::fs::set_permissions(
                project.join(".rustbucket"),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
            assert_eq!(config_dirs_below(&project, None).count(), 0, "{mode:o}");
        }
        std::fs::set_permissions(
            project.join(".rustbucket"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            config_dirs_below(&project, None).collect::<Vec<_>>(),
            [project.join(".rustbucket")]
        );
    }

    #[test]
    fn a_link_out_of_its_directory_does_not_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join("docs")).unwrap();
        std::fs::write(tmp.path().join("secret"), "key").unwrap();
        std::fs::write(project.join("docs/rules.md"), "rules").unwrap();
        std::os::unix::fs::symlink("../secret", project.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink("docs/rules.md", project.join("CLAUDE.md")).unwrap();

        assert_eq!(resolve_inside(&project.join("AGENTS.md"), &project), None);
        assert_eq!(
            resolve_inside(&project.join("CLAUDE.md"), &project),
            Some(project.join("docs/rules.md").canonicalize().unwrap())
        );
        assert_eq!(resolve_inside(&project.join("gone.md"), &project), None);
    }

    #[test]
    fn a_directory_others_can_write_yields_no_rb() {
        // Another user can create `.rustbucket` in a directory like `/tmp` after the
        // walk has looked, so such a directory yields none, present or not.
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        std::fs::create_dir_all(shared.join(".git")).unwrap();
        for mode in [0o1777, 0o777, 0o775] {
            std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(config_dirs_below(&shared, None).count(), 0, "{mode:o}");
        }
        std::fs::create_dir(shared.join(".rustbucket")).unwrap();
        std::fs::set_permissions(
            shared.join(".rustbucket"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(config_dirs_below(&shared, None).count(), 0);

        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            config_dirs_below(&shared, None).collect::<Vec<_>>(),
            [shared.join(".rustbucket")]
        );
    }

    #[test]
    fn a_rb_another_user_owns_is_skipped() {
        // Another user's uid, whoever we run as: no chown, so it holds for
        // root, for non-root and inside a user namespace alike.
        assert!(owned_alone(1000, 0o755, 1000));
        assert!(!owned_alone(1001, 0o755, 1000), "another owner");
        assert!(!owned_alone(0, 0o755, 1000), "root's is not ours");
        assert!(!owned_alone(1000, 0o775, 1000), "group-writable");
        assert!(!owned_alone(1000, 0o757, 1000), "other-writable");
        assert!(!owned_alone(1000, 0o777, 1000));
        assert!(owned_alone(0, 0o755, 0));

        // A directory we made ourselves is ours, for every user.
        let tmp = tempfile::tempdir().unwrap();
        assert!(owned_by_us_alone(&std::fs::metadata(tmp.path()).unwrap()));
    }

    #[test]
    fn a_directory_only_we_or_root_can_change_is_held_safely() {
        assert!(only_changed_by(1000, 0o755, 1000));
        assert!(only_changed_by(0, 0o755, 1000), "root's own directory");
        assert!(!only_changed_by(1001, 0o755, 1000), "another user's");
        assert!(!only_changed_by(0, 0o775, 1000), "group-writable");
        assert!(!only_changed_by(1000, 0o757, 1000), "other-writable");
        let tmp = tempfile::tempdir().unwrap();
        assert!(only_we_change(&std::fs::metadata(tmp.path()).unwrap()));
    }

    fn dirs(layout: &[&str]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        for dir in layout {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        tmp
    }

    #[test]
    fn the_nearest_dot_rustbucket_is_the_project_root() {
        let tmp = dirs(&["a/.rustbucket", "a/b/.rustbucket", "a/b/c/d"]);
        let cwd = tmp.path().join("a/b/c/d");
        assert_eq!(project_root_below(&cwd, None), tmp.path().join("a/b"));
    }

    #[test]
    fn a_dot_rustbucket_wins_over_the_git_root_above_it() {
        let tmp = dirs(&["repo/.git", "repo/pkg/.rustbucket", "repo/pkg/src"]);
        let cwd = tmp.path().join("repo/pkg/src");
        assert_eq!(project_root_below(&cwd, None), tmp.path().join("repo/pkg"));
    }

    #[test]
    fn without_dot_rustbucket_the_git_root_is_the_project_root() {
        let tmp = dirs(&["repo/.git", "repo/src/deep"]);
        let cwd = tmp.path().join("repo/src/deep");
        assert_eq!(project_root_below(&cwd, None), tmp.path().join("repo"));
    }

    #[test]
    fn a_git_file_marks_a_work_tree_too() {
        let tmp = dirs(&["wt/src"]);
        std::fs::write(tmp.path().join("wt/.git"), "gitdir: /elsewhere").unwrap();
        let cwd = tmp.path().join("wt/src");
        assert_eq!(project_root_below(&cwd, None), tmp.path().join("wt"));
    }

    #[test]
    fn a_dot_rustbucket_above_the_git_root_does_not_apply_inside_it() {
        let tmp = dirs(&[".rustbucket", "repo/.git", "repo/src"]);
        let cwd = tmp.path().join("repo/src");
        assert_eq!(project_root_below(&cwd, None), tmp.path().join("repo"));
    }

    #[test]
    fn with_neither_the_directory_itself_is_the_root() {
        let tmp = dirs(&["loose/dir"]);
        let cwd = tmp.path().join("loose/dir");
        // The walk ends at the temp dir, not at the filesystem root: what
        // the host keeps above it (a `.git` in `/tmp`) is no part of the test.
        assert_eq!(
            project_root_below(&cwd, Some(tmp.path().to_path_buf())),
            cwd
        );
    }

    #[test]
    fn the_home_dot_rustbucket_counts_and_ends_the_walk() {
        let tmp = dirs(&["home/.rustbucket", "home/notes", ".rustbucket"]);
        let home = tmp.path().join("home");
        let cwd = home.join("notes");
        assert_eq!(project_root_below(&cwd, Some(home.clone())), home);
        // Without a `.rustbucket` in home, nothing above it applies.
        std::fs::remove_dir(home.join(".rustbucket")).unwrap();
        assert_eq!(project_root_below(&cwd, Some(home)), cwd);
    }

    #[test]
    fn a_dot_rustbucket_the_config_lookup_refuses_is_no_project() {
        let tmp = dirs(&["repo/.git", "repo/.rustbucket", "repo/src"]);
        let repo = tmp.path().join("repo");
        let cwd = repo.join("src");
        assert_eq!(project_root_below(&cwd, None), repo, "a safe .rustbucket");
        // Others can write the .rustbucket: the lookup skips it, and so does this.
        std::fs::set_permissions(
            repo.join(".rustbucket"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("src/.rustbucket")).unwrap();
        std::fs::set_permissions(
            repo.join("src/.rustbucket"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert_eq!(
            project_root_below(&cwd, None),
            repo,
            "git root, not an unsafe .rustbucket"
        );
        // Others can write the directory holding the .rustbucket: also refused.
        std::fs::set_permissions(
            repo.join(".rustbucket"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o777)).unwrap();
        let loose = dirs(&["x/.rustbucket", "x/y"]);
        std::fs::set_permissions(
            loose.path().join("x"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let cwd = loose.path().join("x/y");
        assert_eq!(
            project_root_below(&cwd, Some(loose.path().to_path_buf())),
            cwd
        );
    }

    #[test]
    fn under_a_home_dot_rustbucket_an_answer_belongs_to_the_directory() {
        let tmp = dirs(&[
            "home/.rustbucket",
            "home/scratch",
            "home/repo/.git",
            "home/repo/src",
        ]);
        let home = tmp.path().join("home");
        let scratch = home.join("scratch");
        assert_eq!(
            project_state_key_below(&scratch, Some(home.clone())),
            scratch
        );
        assert_eq!(project_state_key_below(&home, Some(home.clone())), home);
        // A repository under home is a project of its own.
        let src = home.join("repo/src");
        assert_eq!(
            project_state_key_below(&src, Some(home.clone())),
            home.join("repo")
        );
        // Without the home `.rustbucket` the root was never home.
        std::fs::remove_dir(home.join(".rustbucket")).unwrap();
        assert_eq!(project_state_key_below(&scratch, Some(home)), scratch);
    }
}
