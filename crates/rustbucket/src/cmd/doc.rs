//! `rustbucket doc`: the docs that ship in the binary, for a person or an
//! agent with no source checkout. The runtime's docs (`runtime/doc/*.md`) and
//! the bundled plugins' (`plugins/<name>/doc/*.md`) are topics. A path under
//! `runtime/` or `plugins/` prints a shipped file, so the defaults a config
//! changes (the keymaps, the statusline, an option schema) can be read too.

use crate::bundle::{DOCS, FILES};
use crate::cli::DocArgs;
use anyhow::{Result, bail};
use rb_engine::config::AppConfig;
use std::fmt::Write as _;
use std::path::Path;

pub fn run(config: &AppConfig, args: &DocArgs) -> Result<()> {
    let text = match args.topic.as_deref() {
        None => index(&config.paths.config_dir, &config.paths.cache_dir),
        Some(topic) => show(topic)?,
    };
    print!("{text}");
    if !text.ends_with('\n') {
        println!();
    }
    Ok(())
}

/// One topic: its name and the path of its file in the tables.
struct Topic {
    name: String,
    path: &'static str,
    text: &'static str,
}

/// Every topic, the runtime's first, each group by name.
fn topics() -> Vec<Topic> {
    let mut runtime: Vec<Topic> = DOCS
        .iter()
        .filter_map(|(path, text)| {
            let name = path.strip_prefix("runtime/doc/")?.strip_suffix(".md")?;
            Some(Topic {
                name: name.to_string(),
                path,
                text,
            })
        })
        .collect();
    runtime.sort_by(|a, b| a.name.cmp(&b.name));
    let mut plugins: Vec<Topic> = FILES
        .iter()
        .filter_map(|(path, text)| {
            let (plugin, rest) = path.strip_prefix("plugins/")?.split_once('/')?;
            let file = rest.strip_prefix("doc/")?.strip_suffix(".md")?;
            if file.contains('/') {
                return None;
            }
            let name = if file == plugin {
                plugin.to_string()
            } else {
                format!("{plugin}/{file}")
            };
            Some(Topic { name, path, text })
        })
        .collect();
    plugins.sort_by(|a, b| a.name.cmp(&b.name));
    runtime.extend(plugins);
    runtime
}

/// What a topic is about: the `description` of the component's or plugin's
/// manifest, else the first paragraph of the doc.
fn summary(topic: &Topic) -> String {
    let manifest = topic
        .path
        .strip_suffix(".md")
        .and_then(|p| {
            p.strip_prefix("runtime/doc/")
                .map(|name| format!("runtime/{name}/plugin.json"))
        })
        .or_else(|| {
            let plugin = topic.path.strip_prefix("plugins/")?.split_once('/')?.0;
            Some(format!("plugins/{plugin}/plugin.json"))
        });
    let described = manifest
        .and_then(|manifest| FILES.iter().find(|(path, _)| *path == manifest))
        .and_then(|(_, text)| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|json| json["description"].as_str().map(str::to_string));
    let line = described.unwrap_or_else(|| {
        topic
            .text
            .lines()
            .map(str::trim)
            .skip_while(|line| line.is_empty() || line.starts_with('#'))
            .take_while(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    });
    clip(&line, 100)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max - 1).collect();
    format!("{}…", cut.trim_end())
}

/// The list `rustbucket doc` prints with no topic.
fn index(config_dir: &Path, cache_dir: &Path) -> String {
    let topics = topics();
    let width = topics.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut out =
        String::from("The docs that ship with rustbucket. `rustbucket doc <topic>` prints one.\n");
    for (heading, runtime) in [("Runtime components", true), ("Bundled plugins", false)] {
        let _ = write!(out, "\n{heading}:\n");
        for topic in topics
            .iter()
            .filter(|t| t.path.starts_with("runtime/") == runtime)
        {
            let _ = writeln!(out, "  {:width$}  {}", topic.name, summary(topic));
        }
    }
    let _ = write!(
        out,
        "\nShipped files: `rustbucket doc runtime/<path>` or `rustbucket doc plugins/<path>` \
         prints one, and a directory lists its files.\n\
         \nYour config directory: {}\n\
         The Lua API stubs (`rb.*` and every `rb.opt` option, written by the daemon): {}\n",
        config_dir.display(),
        rb_engine::health::types_dir(cache_dir).display(),
    );
    out
}

/// A topic's doc, a shipped file, or the files of a shipped directory.
fn show(topic: &str) -> Result<String> {
    if let Some(found) = topics().into_iter().find(|t| t.name == topic) {
        return Ok(found.text.to_string());
    }
    if topic.starts_with("runtime/") || topic.starts_with("plugins/") {
        let shipped = || FILES.iter().chain(DOCS.iter());
        if let Some((_, text)) = shipped().find(|(path, _)| *path == topic) {
            return Ok((*text).to_string());
        }
        let dir = format!("{}/", topic.trim_end_matches('/'));
        let mut files: Vec<&str> = shipped()
            .map(|(path, _)| *path)
            .filter(|path| path.starts_with(&dir))
            .collect();
        if !files.is_empty() {
            files.sort_unstable();
            return Ok(files.join("\n") + "\n");
        }
        bail!(
            "no shipped file or directory {topic}. `rustbucket doc runtime/` lists the runtime's files"
        );
    }
    bail!("no doc named {topic}. `rustbucket doc` lists the topics")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runtime_doc_is_a_topic_that_prints_its_file() {
        assert!(!DOCS.is_empty());
        for (path, text) in DOCS {
            let name = path
                .strip_prefix("runtime/doc/")
                .and_then(|p| p.strip_suffix(".md"))
                .unwrap();
            assert_eq!(show(name).unwrap(), *text, "{name}");
        }
    }

    #[test]
    fn a_bundled_plugins_doc_is_a_topic_by_the_plugins_name() {
        let git = FILES
            .iter()
            .find(|(path, _)| *path == "plugins/git/doc/git.md")
            .unwrap()
            .1;
        assert_eq!(show("git").unwrap(), git);
    }

    #[test]
    fn a_shipped_path_prints_the_file_and_a_directory_lists_its_files() {
        let keymaps = "runtime/ui/lua/rb/ui/keymaps.lua";
        let text = FILES.iter().find(|(path, _)| *path == keymaps).unwrap().1;
        assert_eq!(show(keymaps).unwrap(), text);
        assert_eq!(
            show("runtime/doc/ui.md").unwrap(),
            show("ui").unwrap(),
            "a doc by its path"
        );
        let listed = show("runtime/ui/lua/rb/ui/").unwrap();
        assert!(listed.lines().any(|line| line == keymaps), "{listed}");
        assert_eq!(listed, show("runtime/ui/lua/rb/ui").unwrap());
        for missing in ["nothing", "runtime/nothing", "plugins/git/nothing.lua"] {
            assert!(show(missing).is_err(), "{missing}");
        }
    }

    #[test]
    fn the_index_lists_every_topic_and_where_the_config_and_the_stubs_are() {
        let text = index(Path::new("/cfg/rustbucket"), Path::new("/cache/rustbucket"));
        for topic in topics() {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(&format!("{} ", topic.name))),
                "{}: {text}",
                topic.name
            );
        }
        assert!(
            text.contains("Your config directory: /cfg/rustbucket\n"),
            "{text}"
        );
        assert!(text.contains(": /cache/rustbucket/types\n"), "{text}");
    }
}
