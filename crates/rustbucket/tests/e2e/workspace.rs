//! Guards for the workspace: the build-hygiene settings in the Cargo
//! manifests and the justfile, the crate graph, and the log targets.
//!
//! Each build-hygiene guard fails if the setting that keeps `target/` small
//! is lost. Profiles apply at the workspace root only, so the profile tables
//! are read from the root manifest. The library and binary tables are read
//! from this crate's manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const ROOT_MANIFEST: &str = include_str!("../../../../Cargo.toml");
const MANIFEST: &str = include_str!("../../Cargo.toml");
const JUSTFILE: &str = include_str!("../../../../justfile");

/// Lines of one table, from its header to the next header.
fn table<'a>(src: &'a str, header: &str) -> Vec<&'a str> {
    src.lines()
        .skip_while(|l| l.trim() != header)
        .skip(1)
        .take_while(|l| !l.trim_start().starts_with('['))
        .map(str::trim)
        .collect()
}

#[test]
fn dependencies_build_without_debuginfo() {
    assert!(table(ROOT_MANIFEST, "[profile.dev.package.\"*\"]").contains(&"debug = false"));
}

#[test]
fn own_code_keeps_line_tables_for_backtraces() {
    assert!(table(ROOT_MANIFEST, "[profile.dev]").contains(&"debug = \"line-tables-only\""));
}

/// The crates the dev and test builds optimize. Cargo ignores a profile table
/// in a member manifest without a warning, so they live at the root and
/// nowhere else.
#[test]
fn optimized_dependencies_are_set_at_the_workspace_root() {
    for name in [
        "mlua-sys",
        "lua-src",
        "syntect",
        "fancy-regex",
        "regex-automata",
        "regex-syntax",
        "flate2",
        "miniz_oxide",
        "bincode",
        "pulldown-cmark",
        "sha2",
    ] {
        let header = format!("[profile.dev.package.{name}]");
        assert!(
            table(ROOT_MANIFEST, &header).contains(&"opt-level = 2"),
            "{header} is missing at the root"
        );
    }
    assert!(
        !MANIFEST.lines().any(|l| l.starts_with("[profile")),
        "a profile table in a member manifest has no effect"
    );
}

#[test]
fn test_profile_inherits_dev() {
    assert!(
        !ROOT_MANIFEST
            .lines()
            .any(|l| l.starts_with("[profile.test"))
    );
}

#[test]
fn one_binary_without_a_test_harness() {
    assert_eq!(MANIFEST.matches("[[bin]]").count(), 1);
    let bin = table(MANIFEST, "[[bin]]");
    assert!(bin.contains(&"name = \"rustbucket\""));
    assert!(bin.contains(&"doc = false"));
    assert!(bin.contains(&"test = false"));
    assert!(!std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/bin")).exists());
}

#[test]
fn library_has_no_doctest_pass() {
    assert!(table(MANIFEST, "[lib]").contains(&"doctest = false"));
}

#[test]
fn release_strips_symbols_and_keeps_unwinding() {
    let release = table(ROOT_MANIFEST, "[profile.release]");
    assert!(release.contains(&"strip = \"symbols\""));
    assert!(!release.iter().any(|l| l.starts_with("panic")));
}

#[test]
fn gate_formats_without_a_build_slot() {
    let gate = table(JUSTFILE, "gate:");
    assert!(gate.contains(&"cargo fmt --all -- --check"));
    assert!(
        !gate
            .iter()
            .any(|l| l.contains("fmt") && l.contains("{{cargo}}"))
    );
}

/// The gate runs the tests through the leak check, which fails when a run
/// leaves a temp entry or a process behind.
#[test]
fn gate_runs_the_tests_under_the_leak_check() {
    let gate = table(JUSTFILE, "gate:");
    assert!(gate.iter().any(|l| l.contains("scripts/leak-check.sh")));
    assert!(
        !gate.iter().any(|l| l.contains("test --locked")),
        "a bare test run in the gate skips the leak check"
    );
    assert!(
        table(JUSTFILE, "leak-check *args=\"\":")
            .iter()
            .any(|l| l.contains("scripts/leak-check.sh"))
    );
}

// -------------------------------------------------------------------------
// The crate graph
// -------------------------------------------------------------------------

/// `A -> B`: `A` lists `B` under `[dependencies]`. Every crate has a row, so
/// a new crate fails the test until the table names it. The edges are those
/// of architecture section 2 for the crates that exist, and two more: `rustbucket`
/// links `rb-tools` for the entry point of the process that converts web
/// pages (`rustbucket convert-html`), which is the host's own binary, and `rb-mcp` for
/// the MCP server that `rustbucket mcp serve` runs over stdio. The shared Lua config
/// collector also links the schema crate for data-only patches and provenance.
const NORMAL_EDGES: &[(&str, &[&str])] = &[
    ("rb-agent", &["rb-providers", "rb-schema", "rb-tools"]),
    // The runtime and the in-tree plugins as embedded text, std only, so
    // `rustbucket` and `rb-harness` embed the same files.
    ("rb-bundle", &[]),
    ("rb-client", &["rb-ipc", "rb-schema", "rb-sys"]),
    ("rb-daemon", &["rb-engine", "rb-ipc", "rb-schema", "rb-sys"]),
    ("rb-diagrams", &[]),
    (
        "rb-engine",
        &[
            "rb-agent",
            "rb-diagrams",
            "rb-ipc",
            "rb-lua",
            "rb-mcp",
            "rb-providers",
            "rb-schema",
            "rb-script",
            "rb-store",
            "rb-sys",
            "rb-tools",
        ],
    ),
    // Test helpers over the engine's public API, for the tests of the crates
    // above it. Only `[dev-dependencies]` list it (see `DEV_EDGES`).
    (
        "rb-engine-testing",
        &[
            "rb-agent",
            "rb-engine",
            "rb-ipc",
            "rb-providers",
            "rb-schema",
            "rb-script",
            "rb-tools",
        ],
    ),
    // The TUI test harness, never shipped: the engine and the TUI in one
    // process over a socket pair, the scripted fake as the model.
    (
        "rb-harness",
        &[
            "rb-bundle",
            "rb-client",
            "rb-daemon",
            "rb-engine",
            "rb-ipc",
            "rb-providers",
            "rb-tui",
        ],
    ),
    // The socket protocol stands on the shared data types. Only the crates
    // that speak the protocol link it, so an edit to it leaves the agent,
    // providers, tools, MCP and Lua kit built.
    ("rb-ipc", &["rb-schema"]),
    // The declarative config collector shares typed patches and provenance.
    ("rb-lua", &["rb-schema"]),
    ("rb-mcp", &["rb-schema", "rb-store", "rb-tools"]),
    ("rb-providers", &["rb-schema", "rb-store", "rb-sys"]),
    ("rb-schema", &[]),
    // The scripting layer: the Lua host, plugins, config and commands. It
    // sits below the engine and reaches it only through the host interface
    // it declares. The few protocol DTOs it names (notices, commands,
    // development) live in `rb_schema::ipc`, so an edit to the protocol
    // leaves it built.
    (
        "rb-script",
        &[
            "rb-agent",
            "rb-lua",
            "rb-providers",
            "rb-schema",
            "rb-store",
            "rb-sweep",
            "rb-tools",
        ],
    ),
    // The files in the data dir that several flows and processes change:
    // `secrets.json` and `state.json`, under a file lock. Std, serde and
    // libc only, so the providers and MCP crates can store logins without
    // linking each other.
    ("rb-store", &[]),
    // The sweep of the test temp parents (`rb-t<pid>`, `rb-r<pid>`): owner
    // markers, the liveness check and the grace period, std only. The
    // dev-only `rb-testing` and the always-compiled `rb_script::testing`
    // share it without an edge the layers forbid, and `rustbucket plugin test`'s
    // scratch and `scripts/cargo` (in shell) make the parents it sweeps.
    ("rb-sweep", &[]),
    // What the operating systems answer differently (is that process
    // running, share this file's blocks), one module per system. Std and
    // libc only, so any crate may link it and none names a system itself.
    ("rb-sys", &[]),
    ("rb-testing", &["rb-sweep"]),
    ("rb-tools", &["rb-diagrams", "rb-schema", "rb-sys"]),
    (
        "rb-tui",
        &[
            "rb-client",
            "rb-diagrams",
            "rb-ipc",
            "rb-lua",
            "rb-schema",
            "rb-sys",
        ],
    ),
    (
        "rustbucket",
        &[
            "rb-agent",
            "rb-bundle",
            "rb-client",
            "rb-daemon",
            "rb-engine",
            "rb-ipc",
            "rb-lua",
            "rb-mcp",
            "rb-providers",
            "rb-schema",
            "rb-sweep",
            "rb-sys",
            "rb-tools",
            "rb-tui",
        ],
    ),
];

/// `A -> B`: `A` lists `B` under `[dev-dependencies]`. Cargo accepts a cycle
/// that passes through a dev-dependency and compiles the crate twice, so this
/// table and the acyclic check below are the only guard for these edges.
/// `rb-daemon`'s tests name provider types and agent definitions, and the
/// engine helpers they use are in `rb-engine-testing`, which `rustbucket` and
/// `rb-daemon` list in their dev edges. That crate depends on the engine, so
/// the engine's own tests cannot list it: they include its source file
/// instead (`rb-engine/src/lib.rs`), and the engine is built once.
/// `rb-providers` runs its drivers against the wire test server. Every crate
/// whose tests make a temp directory takes `TestDir` from `rb-testing`, which
/// links only `rb-sweep`, std-only, and so adds no cycle and no edge the
/// layers forbid. `rb-tui` makes its temp directories with `tempfile`
/// directly, so the one crate the layers confine most gains no edge.
/// `rb-ipc`, `rb-lua` and `rb-schema` make none and have no row.
const DEV_EDGES: &[(&str, &[&str])] = &[
    ("rb-agent", &["rb-testing"]),
    ("rb-client", &["rb-testing"]),
    (
        "rb-daemon",
        &[
            "rb-agent",
            "rb-client",
            "rb-engine-testing",
            "rb-providers",
            "rb-testing",
        ],
    ),
    ("rb-engine", &["rb-testing"]),
    ("rb-harness", &["rb-testing"]),
    ("rb-mcp", &["rb-testing"]),
    ("rb-providers", &["rb-testing"]),
    ("rb-script", &["rb-testing"]),
    ("rb-tools", &["rb-testing"]),
    ("rustbucket", &["rb-engine-testing", "rb-testing"]),
];

type Edges = BTreeMap<String, BTreeSet<String>>;

fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

/// The folder names under `crates/` that hold a manifest.
fn crate_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(crates_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("Cargo.toml").is_file())
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The `rb-*` names a manifest lists under `[dependencies]` and under
/// `[dev-dependencies]`, in that order. Covers `name.workspace = true`,
/// `name = { ... }` and `[dependencies.name]`.
fn manifest_edges(manifest: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut normal = BTreeSet::new();
    let mut dev = BTreeSet::new();
    // Where the entries of the current table go.
    let mut into: Option<&mut BTreeSet<String>> = None;
    for line in manifest.lines().map(str::trim) {
        if let Some(header) = line.strip_prefix('[') {
            let header = header.trim_end_matches(']');
            let (set, name) = if let Some(name) = header.strip_prefix("dependencies.") {
                (Some(&mut normal), Some(name))
            } else if let Some(name) = header.strip_prefix("dev-dependencies.") {
                (Some(&mut dev), Some(name))
            } else if header == "dependencies" {
                (Some(&mut normal), None)
            } else if header == "dev-dependencies" {
                (Some(&mut dev), None)
            } else {
                (None, None)
            };
            match (set, name) {
                (Some(set), Some(name)) if name.starts_with("rb-") => {
                    set.insert(name.to_string());
                    into = None;
                }
                (set, None) => into = set,
                _ => into = None,
            }
        } else if let Some(set) = into.as_deref_mut() {
            let key = line
                .split(['=', '.', ' '])
                .next()
                .unwrap_or_default()
                .trim();
            if key.starts_with("rb-") {
                set.insert(key.to_string());
            }
        }
    }
    (normal, dev)
}

/// Every crate's edges, read from `crates/*/Cargo.toml`.
fn actual_edges() -> (Edges, Edges) {
    let mut normal = Edges::new();
    let mut dev = Edges::new();
    for name in crate_names() {
        let manifest =
            std::fs::read_to_string(crates_dir().join(&name).join("Cargo.toml")).unwrap();
        let (n, d) = manifest_edges(&manifest);
        normal.insert(name.clone(), n);
        if !d.is_empty() {
            dev.insert(name, d);
        }
    }
    (normal, dev)
}

fn edge_table(rows: &[(&str, &[&str])]) -> Edges {
    rows.iter()
        .map(|(krate, targets)| {
            (
                krate.to_string(),
                targets.iter().map(|t| t.to_string()).collect(),
            )
        })
        .collect()
}

/// Lines describing every difference between the manifests and the table.
fn differences(kind: &str, actual: &Edges, expected: &Edges) -> Vec<String> {
    let empty = BTreeSet::new();
    let crates: BTreeSet<&String> = actual.keys().chain(expected.keys()).collect();
    let mut lines = Vec::new();
    for krate in crates {
        let found = actual.get(krate).unwrap_or(&empty);
        let listed = expected.get(krate).unwrap_or(&empty);
        if !actual.contains_key(krate) {
            lines.push(format!(
                "{krate}: the table names a crate that has no manifest"
            ));
        }
        if !expected.contains_key(krate) {
            lines.push(format!(
                "{krate}: the {kind} table has no row for this crate"
            ));
        }
        for target in found.difference(listed) {
            lines.push(format!(
                "{krate} -> {target}: a new {kind} edge. Cut it, or change the table in the commit that means to"
            ));
        }
        for target in listed.difference(found) {
            lines.push(format!(
                "{krate} -> {target}: the {kind} edge is gone. Delete it from the table"
            ));
        }
    }
    lines
}

#[test]
fn normal_edges_match_the_table() {
    let (normal, _) = actual_edges();
    let lines = differences("normal", &normal, &edge_table(NORMAL_EDGES));
    assert!(lines.is_empty(), "\n{}", lines.join("\n"));
}

#[test]
fn dev_edges_match_the_table() {
    let (_, dev) = actual_edges();
    let lines = differences("dev", &dev, &edge_table(DEV_EDGES));
    assert!(lines.is_empty(), "\n{}", lines.join("\n"));
}

#[test]
fn the_tables_are_sorted_and_name_no_crate_twice() {
    for rows in [NORMAL_EDGES, DEV_EDGES] {
        let crates: Vec<&str> = rows.iter().map(|(krate, _)| *krate).collect();
        let mut sorted = crates.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(crates, sorted);
        for (krate, targets) in rows {
            let mut sorted = targets.to_vec();
            sorted.sort();
            sorted.dedup();
            assert_eq!(*targets, sorted.as_slice(), "targets of {krate}");
            assert!(!targets.contains(krate), "{krate} names itself");
        }
    }
}

#[test]
fn the_tables_name_only_crates_of_the_workspace() {
    let names = crate_names();
    for (krate, targets) in NORMAL_EDGES.iter().chain(DEV_EDGES) {
        for name in std::iter::once(krate).chain(targets.iter()) {
            assert!(
                names.iter().any(|n| n == name),
                "{name} has no folder under crates/"
            );
        }
    }
}

/// Dev edges included: a cycle through a dev-dependency is legal in Cargo
/// and builds a crate twice, so it must not exist.
#[test]
fn the_graph_has_no_cycle() {
    let mut graph = Edges::new();
    for rows in [NORMAL_EDGES, DEV_EDGES] {
        for (krate, targets) in rows {
            graph
                .entry(krate.to_string())
                .or_default()
                .extend(targets.iter().map(|t| t.to_string()));
        }
    }
    // Repeatedly remove the crates that depend on nothing left.
    while !graph.is_empty() {
        let leaves: Vec<String> = graph
            .iter()
            .filter(|(_, targets)| targets.is_empty())
            .map(|(krate, _)| krate.clone())
            .collect();
        assert!(!leaves.is_empty(), "a cycle among {:?}", graph.keys());
        for leaf in &leaves {
            graph.remove(leaf);
        }
        for targets in graph.values_mut() {
            for leaf in &leaves {
                targets.remove(leaf);
            }
        }
    }
}

#[test]
fn every_crate_folder_is_its_package_name() {
    for name in crate_names() {
        let manifest =
            std::fs::read_to_string(crates_dir().join(&name).join("Cargo.toml")).unwrap();
        assert!(
            table(&manifest, "[package]").contains(&format!("name = \"{name}\"").as_str()),
            "crates/{name} is a package of another name"
        );
    }
}

#[test]
fn the_manifest_reader_sees_every_table_form() {
    let (normal, dev) = manifest_edges(
        "[package]\nname = \"x\"\nrb-no = 1\n\
         [dependencies]\nanyhow.workspace = true\nrb-a.workspace = true\n\
         rb-b = { workspace = true, optional = true }\nrb-c = { path = \"../rb-c\" }\n\
         [dependencies.rb-d]\npath = \"../rb-d\"\n\
         [dev-dependencies]\nrb-e.workspace = true\n\
         [features]\nrb-no-feature = []\n\
         [workspace.dependencies]\nrb-no-either = { path = \"x\" }\n",
    );
    assert_eq!(
        normal.into_iter().collect::<Vec<_>>(),
        ["rb-a", "rb-b", "rb-c", "rb-d"]
    );
    assert_eq!(dev.into_iter().collect::<Vec<_>>(), ["rb-e"]);
}

/// `rb-schema` is the contract every other crate shares. It depends on no
/// other crate of the workspace, so it can be used with serde alone.
#[test]
fn schema_crate_depends_on_no_workspace_crate() {
    let manifest = std::fs::read_to_string(crates_dir().join("rb-schema/Cargo.toml")).unwrap();
    for line in manifest.lines() {
        assert!(
            !line.trim_start().starts_with("rb-"),
            "rb-schema names another crate: {line}"
        );
    }
}

// -------------------------------------------------------------------------
// Log targets
// -------------------------------------------------------------------------

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            rust_files(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            found.push(path);
        }
    }
}

/// The default log filter is `rustbucket=debug,rb=debug`, and a directive
/// matches targets by prefix. A log macro with an explicit `target:` that
/// names anything else is dropped by it, silently. Every such target starts
/// with `rustbucket::` or `rb_`.
#[test]
fn every_explicit_log_target_is_one_the_default_filter_keeps() {
    // Every crate of the workspace, so a moved file stays covered.
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(crates_dir()).unwrap() {
        let krate = entry.unwrap().path();
        for dir in ["src", "tests"] {
            if krate.join(dir).is_dir() {
                rust_files(&krate.join(dir), &mut paths);
            }
        }
    }
    assert!(paths.len() > 100, "the scan found {} files", paths.len());
    let mut seen = 0;
    for path in paths {
        let text = std::fs::read_to_string(&path).unwrap();
        let code = mask(&text, false);
        for (at, _) in code.match_indices("target: \"") {
            // A log macro's own `target:` follows `!(`. A struct field of
            // that name does not.
            let before = code[..at].trim_end();
            if !before.ends_with("!(") {
                continue;
            }
            let value = &code[at + "target: \"".len()..];
            let value = &value[..value.find('"').unwrap_or(value.len())];
            seen += 1;
            assert!(
                value.starts_with("rustbucket::") || value.starts_with("rb_"),
                "{} has the log target {value:?}, which the default filter drops",
                path.display()
            );
        }
    }
    assert!(seen > 20, "the scan found {seen} explicit log targets");
}

/// `source` with comments blanked and, when `blank_strings` is set, string
/// and character literals blanked too. Same length, same line breaks, so a
/// position in one text is the same position in the other.
fn mask(source: &str, blank_strings: bool) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut [u8], from: usize, to: usize| {
        for byte in &mut out[from..to] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    let ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(bytes.len(), |n| i + n);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 0;
                let mut end = i;
                while end < bytes.len() {
                    if bytes[end..].starts_with(b"/*") {
                        depth += 1;
                        end += 2;
                    } else if bytes[end..].starts_with(b"*/") {
                        depth -= 1;
                        end += 2;
                        if depth == 0 {
                            break;
                        }
                    } else {
                        end += 1;
                    }
                }
                blank(&mut out, i, end);
                i = end;
            }
            b'"' => {
                let mut end = i + 1;
                while end < bytes.len() && bytes[end] != b'"' {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                let end = (end + 1).min(bytes.len());
                if blank_strings {
                    blank(&mut out, i, end);
                }
                i = end;
            }
            b'r' | b'b' if i == 0 || !ident(bytes[i - 1]) => {
                // A raw string: r"..", r#".."#, br"..".
                let start = if bytes[i] == b'b' { i + 1 } else { i };
                let mut quote = start + 1;
                while bytes.get(quote) == Some(&b'#') {
                    quote += 1;
                }
                if bytes.get(start) == Some(&b'r') && bytes.get(quote) == Some(&b'"') {
                    let hashes = quote - start - 1;
                    let mut closing = vec![b'"'];
                    closing.extend(std::iter::repeat_n(b'#', hashes));
                    let end = (quote + 1..bytes.len())
                        .find(|&at| bytes[at..].starts_with(&closing))
                        .map_or(bytes.len(), |at| at + closing.len());
                    if blank_strings {
                        blank(&mut out, i, end);
                    }
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'\'' => {
                // A character literal, or a lifetime or label.
                let end = if bytes.get(i + 1) == Some(&b'\\') {
                    (i + 3..bytes.len())
                        .find(|&at| bytes[at] == b'\'')
                        .map(|at| at + 1)
                } else {
                    let width = source[i + 1..].chars().next().map_or(0, char::len_utf8);
                    (width > 0 && bytes.get(i + 1 + width) == Some(&b'\'')).then_some(i + 2 + width)
                };
                match end {
                    Some(end) => {
                        if blank_strings {
                            blank(&mut out, i, end);
                        }
                        i = end;
                    }
                    None => i += 1,
                }
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("blanking whole literals leaves valid UTF-8")
}

#[test]
fn masking_blanks_comments_and_literals_and_keeps_offsets() {
    let source = "a // crate::x\nb /* crate::y /* nested */ crate::z */ c\n\
                  let s = \"crate::q \\\" crate::r\"; let t = r#\"crate::s\"#; let c = '\\'';\n\
                  fn f<'a>(x: &'a str) { crate::real(); }\n";
    let code = mask(source, true);
    assert_eq!(code.len(), source.len());
    assert_eq!(code.matches('\n').count(), source.matches('\n').count());
    assert_eq!(code.matches("crate::").collect::<Vec<_>>(), ["crate::"]);
    assert!(code.contains("crate::real"));
    // Strings stay when asked, comments never do.
    let kept = mask(source, false);
    assert!(kept.contains("crate::q"));
    assert!(!kept.contains("crate::x"));
}
