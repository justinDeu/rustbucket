//! Readers that walk a directory tree on their own (`grep -r`, `rg`, `fd`,
//! `find`, `git grep --no-index`) read every file under the roots they are
//! given, or under the working directory when they are given none. The path
//! check of the explicit arguments cannot see that: a `**/.env` deny glob has
//! no directory prefix, so no directory is its ancestor. This module names the
//! roots of such a command and walks them, within a budget, looking for a
//! path the caller calls sensitive. Anything it cannot settle (a budget
//! overrun, an unreadable directory, an option that follows symlinks) counts
//! as a hit: the command loses its read-only tag and asks.

use crate::permissions::request::PlainCommand;
use crate::scope::{absolute, canonicalize_lenient};
use std::path::{Path, PathBuf};

/// Entries one walk may look at before the command is judged unsafe.
const WALK_BUDGET: usize = 50_000;

/// What a recursing command will read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Recursion {
    /// Directories it walks, resolved against the base.
    pub roots: Vec<PathBuf>,
    /// It follows symlinks into other trees.
    pub follows: bool,
    /// It skips names starting with `.` while walking.
    pub skips_hidden: bool,
}

/// Letters of single-dash options known to take no value, for working out
/// which words are operands.
const VALUELESS: &str = "nirRHhlcsvwxIaFEPqSuUzLfbo0.";

/// The recursion `command` performs, or `None` when it reads only the files
/// it is named.
pub(crate) fn recursion(command: &PlainCommand, base: &Path) -> Option<Recursion> {
    let program = Path::new(&command.program)
        .file_name()?
        .to_str()?
        .to_string();
    let args = &command.args;
    let short = |arg: &str, letters: &str| {
        arg.starts_with('-')
            && !arg.starts_with("--")
            && arg[1..].chars().any(|c| letters.contains(c))
    };
    let long = |arg: &str, names: &[&str]| {
        arg.strip_prefix("--").is_some_and(|rest| {
            let name = rest.split('=').next().unwrap_or(rest);
            names
                .iter()
                .any(|n| n.starts_with(name) && !name.is_empty())
        })
    };
    let any = |f: &dyn Fn(&str) -> bool| args.iter().any(|a| f(a));

    let (pattern_first, follows, skips_hidden) = match program.as_str() {
        "grep" | "egrep" | "fgrep" => {
            let recursive =
                any(&|a| short(a, "rR") || long(a, &["recursive", "dereference-recursive"]))
                    || any(&|a| short(a, "d") || a.starts_with("--dir"));
            if !recursive {
                return None;
            }
            (
                true,
                any(&|a| short(a, "R") || long(a, &["dereference-recursive"])),
                false,
            )
        }
        // Ignore files (`.ignore`, `.rgignore`, `.fdignore`) can whitelist
        // hidden files and `-g` overrides them, so a hidden file is never
        // assumed skipped.
        "rg" => (true, any(&|a| short(a, "L") || long(a, &["follow"])), false),
        "ag" => (
            true,
            any(&|a| short(a, "f") || long(a, &["follow"])),
            !any(&|a| {
                short(a, "u")
                    || long(a, &["hidden", "unrestricted", "all-types"])
                    || a.starts_with("--skip-vcs")
                    || short(a, "a")
            }),
        ),
        "fd" | "fdfind" => (true, any(&|a| short(a, "L") || long(a, &["follow"])), false),
        // A directory operand compares the files of the same name on both
        // sides, and `-r` goes down: either reads what the tree holds.
        "diff" => (false, false, false),
        "find" => (false, any(&|a| a == "-L" || a == "-follow"), false),
        "tree" => (false, any(&|a| short(a, "l")), false),
        "git" => {
            let sub = args.iter().find(|a| !a.starts_with('-'))?;
            if sub != "grep" {
                return None;
            }
            let walks =
                any(&|a| matches!(a, "--no-index" | "--untracked" | "--no-exclude-standard"));
            if !walks {
                return None;
            }
            (true, false, false)
        }
        _ => return None,
    };

    // Operands: words that are not options. Option values show up here too,
    // which only adds roots that do not exist and are skipped.
    let mut operands: Vec<&str> = Vec::new();
    let mut dashes_done = false;
    let mut unknown_option = false;
    for (index, arg) in args.iter().enumerate() {
        if program == "git" && index == 0 {
            continue;
        }
        if dashes_done || !arg.starts_with('-') || arg == "-" {
            operands.push(arg);
        } else if arg == "--" {
            dashes_done = true;
        } else if arg.starts_with("--") {
            if !arg.contains('=')
                && !long(
                    arg,
                    &[
                        "recursive",
                        "files",
                        "no-index",
                        "untracked",
                        "hidden",
                        "follow",
                        "line-number",
                        "no-heading",
                        "count",
                        "ignore-case",
                        "files-with-matches",
                        "no-messages",
                        "word-regexp",
                        "invert-match",
                        "unrestricted",
                        "no-ignore",
                        "dereference-recursive",
                    ],
                )
            {
                unknown_option = true;
            }
        } else if program != "find" && !arg[1..].chars().all(|c| VALUELESS.contains(c)) {
            unknown_option = true;
        }
    }
    if program == "git" && operands.first().is_some_and(|o| *o == "grep") {
        operands.remove(0);
    }

    let mut paths: Vec<&str> = if program == "find" {
        // Leading operands up to the first expression word.
        let mut leading = Vec::new();
        for arg in args {
            if arg.starts_with('-') && arg != "-" && !matches!(arg.as_str(), "-H" | "-L" | "-P")
                || arg == "("
                || arg == "!"
            {
                break;
            }
            if !matches!(arg.as_str(), "-H" | "-L" | "-P") {
                leading.push(arg.as_str());
            }
        }
        leading
    } else if pattern_first {
        let explicit_pattern = args
            .iter()
            .any(|a| a == "-e" || a == "--regexp" || a.starts_with("--regexp=") || short(a, "e"));
        let skip = usize::from(!explicit_pattern && !operands.is_empty());
        operands.iter().skip(skip).copied().collect()
    } else {
        operands.clone()
    };
    // With fewer than two operands the one may be the pattern, so the working
    // directory is searched too. An unknown option may swallow an operand.
    let implicit = paths.is_empty() || (pattern_first && (unknown_option || operands.len() < 2));
    let mut roots: Vec<PathBuf> = Vec::new();
    if implicit {
        roots.push(base.to_path_buf());
    }
    paths.retain(|p| !p.is_empty());
    for path in paths {
        let full = absolute(path, base);
        if full.is_dir() {
            roots.push(full);
        }
    }
    Some(Recursion {
        roots,
        follows,
        skips_hidden,
    })
}

/// Whether walking `root` meets a path `sensitive` flags, or runs out of
/// budget, or meets a directory it cannot read. Symlinks are not followed,
/// but a link whose target is sensitive counts.
pub(crate) fn walk_meets(
    root: &Path,
    skips_hidden: bool,
    sensitive: &dyn Fn(&Path) -> bool,
) -> bool {
    let mut budget = WALK_BUDGET;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Nothing there, nothing to read.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return true,
        };
        for entry in entries {
            let Ok(entry) = entry else { return true };
            if budget == 0 {
                return true;
            }
            budget -= 1;
            let path = entry.path();
            let name = entry.file_name();
            let hidden = name.as_encoded_bytes().first() == Some(&b'.');
            if hidden && (skips_hidden || name == ".git") {
                continue;
            }
            if sensitive(&path) {
                return true;
            }
            let Ok(kind) = entry.file_type() else {
                return true;
            };
            if kind.is_symlink() {
                if canonicalize_lenient(&path).is_none_or(|real| sensitive(&real)) {
                    return true;
                }
            } else if kind.is_dir() {
                stack.push(path);
            }
        }
    }
    false
}
