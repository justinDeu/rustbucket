//! The UI surface option files (`runtime/ui/options/*.json`), embedded as a
//! table `rb-lua` reads when it registers the options: one file per surface,
//! the file's name without `.json` the surface's name. A new file is a new
//! `rb.opt.ui.<surface>` with no Rust change; `crates/rustbucket/build.rs` also puts
//! it in the binary's bundle, and this table is what the option collector
//! sees, before any Lua runs.

use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("manifest dir"));
    let dir = manifest.join("../../runtime/ui/options");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .flatten()
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    let mut table = String::from("&[\n");
    for entry in entries {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let surface = path.file_stem().and_then(|s| s.to_str()).expect("a name");
        // The same shape a plugin option name has, so the surface can be an
        // option path segment.
        assert!(
            surface
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase())
                && surface
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{surface}: a surface name is a lowercase letter, then lowercase letters, digits or `_`"
        );
        let path = path.canonicalize().expect("the surface options file");
        table.push_str(&format!(
            "    ({:?}, include_str!({:?})),\n",
            surface,
            path.to_string_lossy()
        ));
    }
    table.push_str("]\n");
    let out =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("out dir")).join("surface_options.rs");
    std::fs::write(out, table).expect("write the surface options table");
}
