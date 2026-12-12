//! Writes the tables `src/lib.rs` includes: the runtime and the in-tree
//! plugins, and the runtime's docs.

use std::path::PathBuf;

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

fn main() {
    write_bundle();
}
