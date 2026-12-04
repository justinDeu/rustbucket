//! `rb.path` (`lua-api.md` 1.7): path text, with no filesystem access.
//!
//! Every function works on the text it is given. `normalize` and `relative`
//! are lexical: they do not follow symlinks, so `a/link/..` is `a`.

use super::context::ContextCell;
use super::fail;
use mlua::{Lua, Variadic};
use rb_lua::doc::{FnDoc, bind};

/// `p` with `.` and empty parts gone and `..` folded into the part before
/// it. A relative path keeps the `..` it cannot fold, an absolute one drops
/// them at the root. The empty path is `.`.
pub fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(last) if *last != ".." => {
                    parts.pop();
                }
                _ if absolute => {}
                _ => parts.push(".."),
            },
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_string(),
        (false, false) => joined,
    }
}

/// The path without trailing slashes. A path of slashes only is `/`.
fn trimmed(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && !path.is_empty() {
        "/"
    } else {
        trimmed
    }
}

pub fn dirname(path: &str) -> String {
    let path = trimmed(path);
    if path == "/" {
        return "/".to_string();
    }
    match path.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(at) => trimmed(&path[..at]).to_string(),
    }
}

pub fn basename(path: &str) -> String {
    let path = trimmed(path);
    if path == "/" {
        return path.to_string();
    }
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// The extension of the last part, without the dot. A name that starts with
/// a dot and has no other (`.bashrc`) has none.
pub fn ext(path: &str) -> String {
    let name = basename(path);
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => name[at + 1..].to_string(),
        _ => String::new(),
    }
}

/// `path` as seen from `base`, or `None` when one is absolute and the other
/// is not.
pub fn relative(path: &str, base: &str) -> Option<String> {
    if path.starts_with('/') != base.starts_with('/') {
        return None;
    }
    let path = normalize(path);
    let base = normalize(base);
    let split = |text: &str| -> Vec<String> {
        text.split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .map(str::to_string)
            .collect()
    };
    let (path, base) = (split(&path), split(&base));
    let shared = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    // A `..` left in the base cannot be walked back out of.
    if base[shared..].iter().any(|part| part == "..") {
        return None;
    }
    let mut parts: Vec<&str> = vec![".."; base.len() - shared];
    parts.extend(path[shared..].iter().map(String::as_str));
    Some(if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    })
}

pub fn install(lua: &Lua, context: ContextCell) -> mlua::Result<()> {
    let ns = super::child_table(&rb_lua::rb_table(lua)?, lua, "path")?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.join",
            "fun(...: string): string",
            "Join parts with `/`. An absolute part starts the path again. No part is normalized.",
        ),
        |_, parts: Variadic<String>| {
            let mut path = std::path::PathBuf::new();
            for part in parts.iter() {
                path.push(part);
            }
            Ok(path.to_string_lossy().into_owned())
        },
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.dirname",
            "fun(p: string): string",
            "Everything before the last part: `a/b` gives `a`, `a` gives `.`, `/a` gives `/`.",
        ),
        |_, path: String| Ok(dirname(&path)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.basename",
            "fun(p: string): string",
            "The last part. Trailing slashes do not count.",
        ),
        |_, path: String| Ok(basename(&path)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.ext",
            "fun(p: string): string",
            "The extension of the last part, without the dot: `a/b.tar.gz` gives `gz`. A dot file and a name with no dot give the empty string.",
        ),
        |_, path: String| Ok(ext(&path)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.normalize",
            "fun(p: string): string",
            "Fold `.`, `..` and repeated slashes. Lexical: no symlink is followed and no file is read.",
        ),
        |_, path: String| Ok(normalize(&path)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.is_absolute",
            "fun(p: string): boolean",
            "Whether the path starts with `/`.",
        ),
        |_, path: String| Ok(path.starts_with('/')),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.relative",
            "fun(p: string, base: string): string?",
            "`p` as seen from `base`, `.` when they are the same. `nil` when one is absolute and the other is not.",
        ),
        |_, (path, base): (String, String)| Ok(relative(&path, &base)),
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.expand",
            "fun(p: string): string",
            "Replace a leading `~` with the home directory. Any other path comes back as it was.",
        ),
        move |_, path: String| {
            let home = context
                .get()
                .home
                .or_else(|| std::env::var_os("HOME").map(Into::into));
            let rest = match path.as_str() {
                "~" => Some(""),
                other => other.strip_prefix("~/"),
            };
            Ok(match (rest, home) {
                (Some(rest), Some(home)) => {
                    let home = home.to_string_lossy().into_owned();
                    if rest.is_empty() {
                        home
                    } else {
                        format!("{}/{rest}", home.trim_end_matches('/'))
                    }
                }
                _ => path,
            })
        },
    )?;
    bind(
        lua,
        &ns,
        FnDoc::sig(
            "rb.path.glob_match",
            "fun(pattern: string, p: string): boolean",
            "Whether `p` matches the glob. `*` stays inside one part, `**` crosses parts, `{a,b}` and `[ab]` work.",
        ),
        |_, (pattern, path): (String, String)| {
            let glob = globset::GlobBuilder::new(&pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| fail("rb.path.glob_match", e))?;
            Ok(glob.compile_matcher().is_match(&path))
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_folds_dots_and_slashes() {
        assert_eq!(normalize("a//b/./c/../d/"), "a/b/d");
        assert_eq!(normalize("/a/../.."), "/");
        assert_eq!(normalize("../a/../.."), "../..");
        assert_eq!(normalize(""), ".");
        assert_eq!(normalize("./"), ".");
        assert_eq!(normalize("/"), "/");
    }

    #[test]
    fn dirname_and_basename_follow_posix() {
        assert_eq!(dirname("a/b"), "a");
        assert_eq!(dirname("a"), ".");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(dirname("/"), "/");
        assert_eq!(dirname("a/b/"), "a");
        assert_eq!(dirname(""), ".");
        assert_eq!(basename("a/b/"), "b");
        assert_eq!(basename("/"), "/");
        assert_eq!(basename("a"), "a");
    }

    #[test]
    fn ext_is_the_last_dotted_part_without_the_dot() {
        assert_eq!(ext("a/b.tar.gz"), "gz");
        assert_eq!(ext(".bashrc"), "");
        assert_eq!(ext("a/b"), "");
        assert_eq!(ext("a."), "");
        assert_eq!(ext("x.lua"), "lua");
    }

    #[test]
    fn relative_walks_up_and_refuses_a_mix() {
        assert_eq!(relative("/a/b/c", "/a").as_deref(), Some("b/c"));
        assert_eq!(relative("/a/b", "/a/b").as_deref(), Some("."));
        assert_eq!(relative("/a/x", "/a/b/c").as_deref(), Some("../../x"));
        assert_eq!(relative("a/b", "a").as_deref(), Some("b"));
        assert_eq!(relative("/a", "b"), None);
        assert_eq!(relative("a", "../b"), None);
    }
}
