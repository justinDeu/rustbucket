//! The read deny list: paths a file tool may not read without the owner's
//! answer, wherever the session's roots reach.
//!
//! The list is path globs (`~/.ssh/**`, `**/.env`) from
//! `rb.opt.permissions.read_deny`, layered over the shipped defaults in
//! `rb_schema::config_permissions`: the user's assignment replaces the
//! defaults, a project's or a plugin's only adds. A read whose path matches
//! raises a path-scope request tagged `path.sensitive`
//! ([`crate::permissions::request::PATH_SENSITIVE_TAG`]), which no rule of
//! a mode that allows reads anywhere covers and no reviewer settles — the
//! owner answers. A denied path asks wherever it lies, inside the session's
//! workspace roots too (`ScopeGate::sensitive_inside`). The directory walks
//! of `grep`, `glob` and `read_file` skip denied entries (`ReadDeny` in the
//! call's `ToolState`) and say how many.

use crate::scope::{canonicalize_lenient, expand_home_in};
use std::path::{Component, Path, PathBuf};

/// One component of a compiled glob.
#[derive(Clone, Debug)]
enum Seg {
    Root,
    /// `**`: any number of directories, none included.
    Any,
    /// A name that may hold `*` and `?`.
    Name(Vec<u8>),
}

/// One component of a path being judged.
#[derive(Clone, Copy)]
enum Part<'a> {
    Root,
    Name(&'a [u8]),
    Other,
}

/// The read deny globs of a policy, compiled once: `~` expanded, the literal
/// prefix of each glob canonicalized beside the prefix as written (paths are
/// canonical, so a symlinked home or `~/.ssh` must still match), and the
/// components split. Build it when the policy loads and reuse it for every
/// path.
///
/// A glob is an absolute path whose components may be `**` (any number of
/// directories, none included) or hold `*` and `?` for one component's name.
/// A `**`-rooted glob matches at any depth. A relative glob matches nothing;
/// validation rejects those
/// (`rb_schema::config_permissions::check_read_deny`), so one that reaches
/// here anyway is ignored.
#[derive(Clone, Debug, Default)]
pub struct ReadDeny {
    patterns: Vec<Vec<Seg>>,
    /// The literal prefix of every absolute glob, as written and canonical.
    prefixes: Vec<PathBuf>,
}

impl ReadDeny {
    pub fn new(globs: &[String]) -> Self {
        Self::with_home(globs, std::env::var_os("HOME").as_deref())
    }

    /// [`Self::new`] with the home directory `~` stands for given, not read
    /// from the process environment.
    pub(crate) fn with_home(globs: &[String], home: Option<&std::ffi::OsStr>) -> Self {
        let mut deny = Self::default();
        for glob in globs {
            deny.add(&expand_home_in(glob, home));
        }
        deny
    }

    fn add(&mut self, pattern: &Path) {
        let components: Vec<Component<'_>> = pattern.components().collect();
        let first_is_any = components.first().is_some_and(is_double_star);
        if !pattern.is_absolute() && !first_is_any {
            return;
        }
        let fixed = components
            .iter()
            .take_while(|c| !c.as_os_str().as_encoded_bytes().contains(&b'*'))
            .take_while(|c| !c.as_os_str().as_encoded_bytes().contains(&b'?'))
            .count();
        self.patterns.push(components.iter().map(seg_of).collect());
        if fixed == 0 {
            return;
        }
        let prefix: PathBuf = components[..fixed].iter().collect();
        if let Some(real) = canonicalize_lenient(&prefix).filter(|real| *real != prefix) {
            let mut segs: Vec<Seg> = real.components().map(|c| seg_of(&c)).collect();
            segs.extend(components[fixed..].iter().map(seg_of));
            self.patterns.push(segs);
            self.prefixes.push(real);
        }
        self.prefixes.push(prefix);
    }

    /// Whether `path`, canonical, matches one of the globs.
    pub fn is_denied(&self, path: &Path) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let parts: Vec<Part<'_>> = path.components().map(part_of).collect();
        self.patterns
            .iter()
            .any(|pattern| segs_match(pattern, &parts))
    }

    /// Whether `path` is a proper ancestor of the literal prefix of a glob:
    /// a walk from it reaches denied paths. A `**`-rooted glob has no prefix
    /// and so makes nothing an ancestor.
    pub fn is_ancestor_of_denied(&self, path: &Path) -> bool {
        self.prefixes
            .iter()
            .any(|prefix| prefix != path && prefix.starts_with(path))
    }
}

fn seg_of(component: &Component<'_>) -> Seg {
    match component {
        Component::RootDir => Seg::Root,
        component if is_double_star(component) => Seg::Any,
        component => Seg::Name(component.as_os_str().as_encoded_bytes().to_vec()),
    }
}

fn part_of(component: Component<'_>) -> Part<'_> {
    match component {
        Component::RootDir => Part::Root,
        Component::Normal(name) => Part::Name(name.as_encoded_bytes()),
        _ => Part::Other,
    }
}

fn segs_match(pattern: &[Seg], path: &[Part<'_>]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        // `**` swallows any number of components, none included, so it
        // matches even what is left of the path after it ran dry.
        Some((Seg::Any, rest)) => {
            segs_match(rest, path)
                || path
                    .split_first()
                    .is_some_and(|(_, tail)| segs_match(pattern, tail))
        }
        Some((head, rest)) => path.split_first().is_some_and(|(candidate, tail)| {
            let same = match (head, candidate) {
                (Seg::Root, Part::Root) => true,
                (Seg::Name(pattern), Part::Name(name)) => wild_match(pattern, name),
                _ => false,
            };
            same && segs_match(rest, tail)
        }),
    }
}

fn is_double_star(component: &Component<'_>) -> bool {
    matches!(component, Component::Normal(name) if name.as_encoded_bytes() == b"**")
}

/// Classic `*`/`?` wildcard match over bytes, greedy with backtracking.
fn wild_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denied(globs: &[&str], path: &str) -> bool {
        let globs: Vec<String> = globs.iter().map(|glob| glob.to_string()).collect();
        ReadDeny::new(&globs).is_denied(Path::new(path))
    }

    #[test]
    fn a_directory_glob_covers_the_directory_and_everything_under_it() {
        assert!(denied(&["/home/u/.ssh/**"], "/home/u/.ssh"));
        assert!(denied(&["/home/u/.ssh/**"], "/home/u/.ssh/id_ed25519"));
        assert!(denied(&["/home/u/.ssh/**"], "/home/u/.ssh/agent/sock"));
        assert!(!denied(&["/home/u/.ssh/**"], "/home/u/.sshx"));
        assert!(!denied(&["/home/u/.ssh/**"], "/home/u"));
        // A plain path matches itself and nothing else.
        assert!(denied(&["/home/u/.netrc"], "/home/u/.netrc"));
        assert!(!denied(&["/home/u/.netrc"], "/home/u/.netrc.bak"));
    }

    #[test]
    fn the_shipped_defaults_cover_the_credential_files_of_the_home_directory() {
        let globs = rb_schema::config_permissions::default_read_deny();
        for path in [
            ".claude/.credentials.json",
            ".claude.json",
            ".codex/auth.json",
            ".password-store/mail/me.gpg",
            ".local/share/keyrings/login.keyring",
            ".config/op/config",
            ".cargo/credentials",
            ".bash_history",
            ".zsh_history",
            ".local/share/fish/fish_history",
            ".git-credentials",
            ".config/git/credentials",
        ] {
            let path = format!("/home/u/{path}");
            let home = Some(std::ffi::OsString::from("/home/u"));
            let expanded: Vec<String> = globs
                .iter()
                .map(|g| g.replacen('~', home.as_ref().unwrap().to_str().unwrap(), 1))
                .collect();
            assert!(
                denied(
                    &expanded.iter().map(String::as_str).collect::<Vec<_>>(),
                    &path
                ),
                "{path}"
            );
        }
    }

    #[test]
    fn the_shipped_defaults_cover_the_process_secrets_of_proc() {
        let globs = rb_schema::config_permissions::default_read_deny();
        for path in [
            "/proc/1234/environ",
            "/proc/1234/cmdline",
            "/proc/1234/mem",
            "/proc/1234/root/etc/shadow",
            "/proc/1234/task/1234/environ",
        ] {
            assert!(
                denied(&globs.iter().map(String::as_str).collect::<Vec<_>>(), path),
                "{path}"
            );
        }
        assert!(!denied(
            &globs.iter().map(String::as_str).collect::<Vec<_>>(),
            "/proc/cpuinfo"
        ));
    }

    #[test]
    fn a_leading_double_star_matches_at_any_depth() {
        assert!(denied(&["**/.env"], "/home/u/.env"));
        assert!(denied(&["**/.env"], "/srv/app/.env"));
        assert!(denied(&["**/.env.*"], "/srv/app/.env.local"));
        assert!(!denied(&["**/.env"], "/srv/app/.env.local"));
        assert!(!denied(&["**/.env"], "/srv/app/env"));
    }

    #[test]
    fn a_component_glob_matches_one_components_name() {
        assert!(denied(
            &["/home/u/.config/google-*"],
            "/home/u/.config/google-chrome"
        ));
        assert!(denied(
            &["/home/u/.config/google-*"],
            "/home/u/.config/google-chrome-dev"
        ));
        assert!(!denied(
            &["/home/u/.config/google-*"],
            "/home/u/.config/other"
        ));
        assert!(!denied(
            &["/home/u/.config/google-*"],
            "/home/u/.config/google/chrome"
        ));
    }

    #[test]
    fn a_tilde_glob_reads_the_home_directory() {
        let home = Some(std::ffi::OsStr::new("/home/u"));
        let globs = ["~/.aws/**".to_string()];
        let deny = ReadDeny::with_home(&globs, home);
        assert!(deny.is_denied(Path::new("/home/u/.aws/credentials")));
        assert!(!deny.is_denied(Path::new("/etc/passwd")));
        // With no home the glob is left as written, relative, and matches nothing.
        let deny = ReadDeny::with_home(&globs, None);
        assert!(!deny.is_denied(Path::new("/home/u/.aws/credentials")));
    }

    #[test]
    fn a_relative_glob_matches_nothing() {
        assert!(!denied(&[".env"], "/home/u/.env"));
        assert!(!denied(&["x/**"], "/x/y"));
    }

    #[test]
    fn a_symlinked_prefix_still_matches_the_canonical_path() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(base.join("real/.ssh")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("home")).unwrap();
        // Globs name the home through the link; paths arrive canonical.
        let globs = [format!("{}/home/.ssh/**", base.display())];
        let deny = ReadDeny::new(&globs);
        assert!(deny.is_denied(&base.join("real/.ssh/id_ed25519")));
        assert!(deny.is_denied(&base.join("home/.ssh/id_ed25519")));
        assert!(!deny.is_denied(&base.join("real/.config")));
        assert!(deny.is_ancestor_of_denied(&base.join("real")));
        assert!(deny.is_ancestor_of_denied(&base));
        assert!(!deny.is_ancestor_of_denied(&base.join("real/.ssh")));
        // A symlinked `.ssh` itself.
        std::fs::create_dir_all(base.join("keys")).unwrap();
        std::os::unix::fs::symlink(base.join("keys"), base.join("real/.gnupg")).unwrap();
        let deny = ReadDeny::new(&[format!("{}/real/.gnupg/**", base.display())]);
        assert!(deny.is_denied(&base.join("keys/secring")));
    }
}
