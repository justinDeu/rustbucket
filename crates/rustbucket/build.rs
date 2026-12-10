use std::path::PathBuf;
use std::process::Command;

#[path = "src/update/keys.rs"]
mod keys;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// Every file of the runtime components (`runtime/`) or the in-tree plugins
/// (`plugins/`) that ships in the binary, as the path under `root` (which
/// starts with the component's name) and the absolute path to read it from.
/// Specs under a component's `tests/` stay out: nothing runs them at run
/// time.
fn plugin_files(root: &std::path::Path) -> Vec<(String, std::path::PathBuf)> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, PathBuf)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
            .flatten()
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("under the root")
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                // `<plugin>/tests` holds specs.
                if rel.matches('/').count() == 1 && entry.file_name() == "tests" {
                    continue;
                }
                walk(root, &path, out);
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("lua" | "json" | "md" | "txt")
            ) {
                out.push((rel, path));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

/// Write `bundle.rs` into `OUT_DIR`: the table `src/bundle.rs` includes,
/// `runtime/<name>/...` and `plugins/<name>/...`. The runtime's
/// documentation, `runtime/doc/*.md`, which no component reads, goes to a
/// table of its own, `docs.rs`, for `rustbucket doc`.
fn write_bundle() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let mut table = String::from("&[\n");
    let mut docs = String::from("&[\n");
    for dir in ["runtime", "plugins"] {
        let root = manifest.join("../..").join(dir);
        println!("cargo:rerun-if-changed={}", root.display());
        for (rel, path) in plugin_files(&root) {
            let path = path.canonicalize().expect("plugin file path");
            let entry = format!(
                "    ({:?}, include_str!({:?})),\n",
                format!("{dir}/{rel}"),
                path.to_string_lossy()
            );
            if dir == "runtime" && rel.starts_with("doc/") {
                docs.push_str(&entry);
            } else {
                table.push_str(&entry);
            }
        }
    }
    table.push_str("]\n");
    docs.push_str("]\n");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("out dir"));
    std::fs::write(out.join("bundle.rs"), table).expect("write the bundle table");
    std::fs::write(out.join("docs.rs"), docs).expect("write the docs table");
}

/// The build's update identity, from the build environment: the channel
/// and the sequence a CI build publishes under, the source it updates from,
/// whether a package manager owns it, and the public keys it trusts. A local
/// build has channel `dev`, no sequence and no source.
fn update_identity(commit: &str) -> String {
    let var = |name: &str| {
        println!("cargo:rerun-if-env-changed={name}");
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let channel = var("RUSTBUCKET_CHANNEL").unwrap_or_else(|| "dev".into());
    let sequence = var("RUSTBUCKET_SEQUENCE").unwrap_or_default();
    if !sequence.is_empty() {
        assert!(
            sequence.bytes().all(|b| b.is_ascii_digit()),
            "RUSTBUCKET_SEQUENCE must be a number, not {sequence:?}"
        );
    }
    println!("cargo:rustc-env=RUSTBUCKET_BUILD_CHANNEL={channel}");
    println!("cargo:rustc-env=RUSTBUCKET_BUILD_SEQUENCE={sequence}");
    println!(
        "cargo:rustc-env=RUSTBUCKET_BUILD_UPDATE_URL={}",
        var("RUSTBUCKET_UPDATE_URL").unwrap_or_default()
    );
    println!(
        "cargo:rustc-env=RUSTBUCKET_BUILD_UPDATE={}",
        var("RUSTBUCKET_UPDATE").unwrap_or_default()
    );
    // The public keys that sign this build's updates, all trusted: the
    // environment's (comma or space separated), else every key of the file
    // committed beside this one. A build with none trusts only the keys
    // `RUSTBUCKET_UPDATE_KEYS` names at run time.
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let key_file = manifest.join("update-key.pub");
    // Cargo counts a watched path that does not exist as changed, so watching
    // an absent key file reran this script and rebuilt the crate on every
    // build. The file is only present where releases are built.
    if key_file.exists() {
        println!("cargo:rerun-if-changed={}", key_file.display());
    }
    let keys = match var("RUSTBUCKET_UPDATE_PUBKEY") {
        Some(list) => keys::parse(&keys::split(&list).join("\n"))
            .unwrap_or_else(|error| panic!("RUSTBUCKET_UPDATE_PUBKEY: {error}")),
        None => match std::fs::read_to_string(&key_file) {
            Ok(text) => {
                keys::parse(&text).unwrap_or_else(|error| panic!("{}: {error}", key_file.display()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("reading {}: {error}", key_file.display()),
        },
    };
    println!(
        "cargo:rustc-env=RUSTBUCKET_BUILD_PUBKEYS={}",
        keys.join(",")
    );
    println!(
        "cargo:rustc-env=RUSTBUCKET_BUILD_TARGET={}",
        std::env::var("TARGET").expect("target")
    );
    // A published build names its channel and sequence: `0.1.0-main.1412+b077d665`.
    let package = std::env::var("CARGO_PKG_VERSION").expect("package version");
    if sequence.is_empty() {
        format!("{package}+{commit}")
    } else {
        let short: String = commit.chars().take(8).collect();
        format!("{package}-{channel}.{sequence}+{short}")
    }
}

fn main() {
    write_bundle();

    // CARGO_PKG_VERSION alone never changes between dev builds, so the
    // client/daemon version handshake can't tell a fresh binary from a
    // stale one. Suffix the git describe output to make each commit (and
    // dirty tree) a distinct build identity. A published build carries its
    // channel and sequence instead.
    let describe =
        git(&["describe", "--always", "--dirty=-dirty"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=RUSTBUCKET_GIT_DESCRIBE={describe}");
    let commit = git(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| describe.clone());
    let version = update_identity(if std::env::var_os("RUSTBUCKET_SEQUENCE").is_some() {
        &commit
    } else {
        &describe
    });
    println!("cargo:rustc-env=RUSTBUCKET_BUILD_VERSION={version}");

    // Re-run when HEAD moves so the identity tracks the checkout. The
    // dirty flag can still lag until the next rebuild; that is accepted.
    if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
        // A symbolic HEAD stays unchanged when commits advance its branch.
        if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"])
            && let Some(path) = git(&["rev-parse", "--git-path", &reference])
        {
            println!("cargo:rerun-if-changed={path}");
        }
        if let Some(path) = git(&["rev-parse", "--git-path", "packed-refs"]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
