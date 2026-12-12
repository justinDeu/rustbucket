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
