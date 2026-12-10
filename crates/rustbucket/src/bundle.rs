//! The runtime and the in-tree plugins, embedded in the binary.
//!
//! `build.rs` walks `runtime/` and `plugins/` and writes the table: one entry
//! per file, the path `runtime/<name>/...` or `plugins/<name>/...`, and the
//! file's text. Nothing is
//! written to disk at run time. The daemon resolves the table as its lowest
//! plugin root (`EngineBuilder::bundle`) and the terminal UI loads the UI
//! halves from it (`TuiStartArgs::bundle`).

/// Every file of every runtime component and bundled plugin, as
/// `runtime/<name>/<path>` or `plugins/<name>/<path>`.
pub static FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/bundle.rs"));

/// The runtime's documentation, `runtime/doc/<name>.md`, which `rustbucket
/// doc` prints.
pub static DOCS: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/docs.rs"));

#[cfg(test)]
mod tests {
    use super::{DOCS, FILES};
    use std::path::Path;

    fn on_disk(dir: &Path, root: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            if path.is_dir() {
                if rel.matches('/').count() == 1 && rel.ends_with("/tests") {
                    continue;
                }
                on_disk(&path, root, out);
            } else if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("lua" | "json" | "md" | "txt")
            ) {
                out.push(rel);
            }
        }
    }

    /// The files of `<repo>/<dir>` the table holds: `runtime/doc` holds the
    /// runtime's documentation, which no component reads.
    fn expected(dir: &str) -> Vec<String> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(dir);
        let mut disk = Vec::new();
        on_disk(&root, &root, &mut disk);
        disk.into_iter()
            .filter(|rel| !(dir == "runtime" && rel.starts_with("doc/")))
            .map(|rel| format!("{dir}/{rel}"))
            .collect()
    }

    #[test]
    fn the_table_is_every_file_of_runtime_and_plugins_and_the_text_of_each() {
        let mut disk = expected("runtime");
        disk.extend(expected("plugins"));
        disk.sort();
        let mut table: Vec<&str> = FILES.iter().map(|(path, _)| *path).collect();
        table.sort();
        assert_eq!(table, disk);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (path, text) in FILES {
            assert_eq!(
                *text,
                std::fs::read_to_string(repo.join(path)).unwrap(),
                "{path}"
            );
        }
    }

    /// Each worked example of a shipped skill is run by a spec of its
    /// component: the spec holds the example's text, byte for byte.
    #[test]
    fn every_lua_example_of_a_shipped_skill_is_in_a_spec_of_its_component() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut examples = 0;
        for (path, text) in FILES {
            let Some(rest) = path.strip_suffix("/SKILL.md") else {
                continue;
            };
            let mut parts = rest.splitn(3, '/');
            let (Some(dir), Some(component)) = (parts.next(), parts.next()) else {
                continue;
            };
            let tests = repo.join(dir).join(component).join("tests");
            let specs: String = std::fs::read_dir(&tests)
                .unwrap_or_else(|e| panic!("{path}: {}: {e}", tests.display()))
                .flatten()
                .filter(|entry| entry.file_name().to_string_lossy().ends_with("_spec.lua"))
                .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
                .collect();
            for block in text.split("```lua\n").skip(1) {
                let code = &block[..block.find("```").expect("a closed block")];
                examples += 1;
                assert!(
                    specs.contains(code),
                    "{path}: no spec under {} runs this example:\n{code}",
                    tests.display()
                );
            }
        }
        assert!(examples > 0, "the shipped skills have examples");
    }

    #[test]
    fn the_docs_table_is_every_runtime_doc_and_its_text() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../runtime");
        let mut disk = Vec::new();
        on_disk(&root, &root, &mut disk);
        let mut disk: Vec<String> = disk
            .into_iter()
            .filter(|rel| rel.starts_with("doc/"))
            .map(|rel| format!("runtime/{rel}"))
            .collect();
        disk.sort();
        let mut table: Vec<&str> = DOCS.iter().map(|(path, _)| *path).collect();
        table.sort();
        assert_eq!(table, disk);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (path, text) in DOCS {
            assert_eq!(*text, std::fs::read_to_string(repo.join(path)).unwrap());
        }
    }

    #[test]
    fn every_component_and_plugin_has_a_manifest_and_a_doc_and_names_no_other_system() {
        let mut names: Vec<(&str, &str)> = FILES
            .iter()
            .filter_map(|(path, _)| {
                let (dir, rest) = path.split_once('/')?;
                Some((dir, rest.split_once('/')?.0))
            })
            .collect();
        names.dedup();
        let runtime: Vec<&str> = names
            .iter()
            .filter(|(dir, _)| *dir == "runtime")
            .map(|(_, name)| *name)
            .collect();
        let plugins: Vec<&str> = names
            .iter()
            .filter(|(dir, _)| *dir == "plugins")
            .map(|(_, name)| *name)
            .collect();
        let want = vec![
            "agents",
            "export",
            "format",
            "health",
            "kit",
            "msg",
            "permissions",
            "prompt",
            "providers",
            "reminders",
            "rustbucket",
            "selfdev",
            "teams-ui",
            "themes",
            "todo",
            "ui",
            "update-ui",
            "usage-status",
            "util",
        ];
        assert_eq!(runtime, want);
        assert_eq!(plugins, ["dictation", "git", "vim"]);
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (dir, name) in names {
            assert!(
                FILES
                    .iter()
                    .any(|(p, _)| *p == format!("{dir}/{name}/plugin.json")),
                "{name} has a manifest"
            );
            let doc = match dir {
                "runtime" => format!("runtime/doc/{name}.md"),
                _ => format!("plugins/{name}/doc/{name}.md"),
            };
            assert!(repo.join(&doc).is_file(), "{name} has {doc}");
        }
        for (path, text) in FILES {
            assert!(
                !text.to_lowercase().contains(&["clank", "eros"].concat()),
                "{path} names another system"
            );
        }
    }
}
