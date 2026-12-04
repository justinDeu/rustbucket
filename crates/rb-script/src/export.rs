//! The Markdown export of a session, rendered by Lua.
//!
//! The `export` runtime component's `rb.export.markdown.render` turns the
//! transcript into text, so a user changes the format by putting a module of
//! that name in the config directory. `rustbucket sessions export` runs with no
//! daemon and `/export` reads a session that may not be open, so neither can
//! ask a session's VM. This builds a small VM of its own: the base `rb`
//! namespaces and the module roots of the user's config directory, then the
//! `export` and `util` components. Nothing else loads, and no user file runs
//! apart from the module `render` lives in.

use crate::plugins::Candidate;
use anyhow::{Result, anyhow, bail};
use rb_agent::session::SessionRecord;
use rb_agent::session::export::{EXPORT_MARKER, export_json};
use rb_lua::runtime_path::{ModuleRoot, config_root, set_module_roots};
use rb_lua::{Owner, Root, Vm, VmOptions, json};
use std::path::Path;
use std::time::Duration;

/// The longest the renderer may run. A transcript of thousands of messages
/// renders in well under a second.
const BUDGET: Duration = Duration::from_secs(20);

/// The components the renderer's modules come from.
const COMPONENTS: [&str; 2] = ["export", "util"];

/// The Markdown of `record`. `bundled` is the runtime and bundled plugins the
/// binary embeds, and `config_dir` the user's config directory, whose
/// `lua/rb/export/markdown.lua` replaces the component's module. A text that
/// does not start with the export marker gets it as a first line, because a
/// later export replaces only a file that starts with it.
pub fn render_markdown(
    bundled: &[Candidate],
    config_dir: Option<&Path>,
    record: &SessionRecord,
) -> Result<String> {
    let vm = Vm::new(VmOptions::default()).map_err(|e| anyhow!("cannot build a Lua VM: {e}"))?;
    let lua = vm.lua();
    rb_lua::base::install(lua).map_err(|e| anyhow!("cannot set up the Lua API: {e}"))?;
    let mut roots = Vec::new();
    if let Some(dir) = config_dir {
        roots.push(ModuleRoot::new(config_root(dir), "user"));
    }
    for name in COMPONENTS {
        let Some(candidate) = bundled
            .iter()
            .rev()
            .find(|candidate| candidate.dir_name == name)
        else {
            bail!("the `{name}` runtime component is not part of this build");
        };
        roots.push(ModuleRoot::for_plugin(
            candidate.root.clone(),
            "runtime",
            name,
        ));
    }
    set_module_roots(lua, roots).map_err(|e| anyhow!("cannot set the module path: {e}"))?;
    let session = json::to_lua(lua, &export_json(record))
        .map_err(|e| anyhow!("cannot hand the session to Lua: {e}"))?;
    let text: mlua::Value = vm
        .with_root(Root::new(Owner::User, "export".to_string()), || {
            rb_lua::deadline::with_budget(
                lua,
                BUDGET,
                "the export renderer ran past its time budget",
                || {
                    let module: mlua::Table = lua
                        .load("return require('rb.export.markdown')")
                        .set_name("=export")
                        .eval()?;
                    let render: mlua::Function = module.get("render")?;
                    render.call(session)
                },
            )
        })
        .map_err(|e| anyhow!("rb.export.markdown.render failed: {e}"))?;
    let mlua::Value::String(text) = text else {
        bail!("rb.export.markdown.render must return a string");
    };
    let text = text
        .to_str()
        .map_err(|_| anyhow!("rb.export.markdown.render returned text that is not UTF-8"))?
        .to_string();
    if text.starts_with(EXPORT_MARKER) {
        Ok(text)
    } else {
        Ok(format!("{EXPORT_MARKER}\n\n{text}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::scan;
    use rb_schema::plugin::PluginOrigin;
    use rb_schema::transcript::{ContentBlock, ImageRef, Role, TranscriptMessage};
    use std::path::PathBuf;

    const TOOL_TEXT_MAX: usize = 4000;

    fn repo() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn bundled() -> Vec<Candidate> {
        scan(&PluginOrigin::Runtime, 0, &repo().join("runtime"))
    }

    fn render(record: &SessionRecord) -> String {
        render_markdown(&bundled(), None, record).unwrap()
    }

    fn session() -> SessionRecord {
        let mut s = SessionRecord::new("anthropic", "claude-x", "/work/proj");
        s.id = "0123456789abcdef".to_string();
        s.created_at = 1_760_000_000;
        s.updated_at = 1_760_003_600;
        s.messages
            .push(TranscriptMessage::user_text("Fix the build"));
        s.messages.push(TranscriptMessage::new(
            Role::Assistant,
            vec![
                ContentBlock::Thinking {
                    text: "secret plan".into(),
                    signature: None,
                    replay: None,
                },
                ContentBlock::Text {
                    text: "Looking.".into(),
                },
                ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": "a.rs"}),
                    preview: None,
                },
            ],
        ));
        s.messages.push(TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                output: "fn main() {}\n```\nnested fence\n```".into(),
                is_error: false,
                tool_name: Some("read_file".into()),
                input: None,
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        ));
        s
    }

    /// `session()` with ids and times that do not change between runs, a
    /// name and a closing answer.
    fn pinned() -> SessionRecord {
        let mut s = session();
        s.title = Some(rb_schema::session::SessionTitle::user("Build fix"));
        s.messages
            .push(TranscriptMessage::assistant_text("The build passes now."));
        for (n, message) in s.messages.iter_mut().enumerate() {
            message.id = format!("m{}", n + 1);
            message.created_at = 1_760_000_000 + n as u64 * 60;
        }
        s
    }

    // The golden files are what the Rust renderer wrote before the Markdown
    // moved to Lua, byte for byte. To accept a change on purpose, run the
    // test with `UPDATE_GOLDEN=1`.
    fn check_golden(name: &str, actual: &str) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/testdata")
            .join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("golden file {}: {e}", path.display()));
        assert_eq!(actual, expected, "{name} differs from the export");
    }

    #[test]
    fn the_markdown_export_of_a_fixture_session_matches_its_golden() {
        check_golden("export_fixture.md", &render(&pinned()));
    }

    /// Every block type the export knows, the ones it skips, an edited call,
    /// output past the cap and non-ASCII text.
    #[test]
    fn the_markdown_export_of_the_rich_fixture_matches_its_golden() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/export_rich.json");
        let record: SessionRecord =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        check_golden("export_rich.md", &render(&record));
    }

    #[test]
    fn markdown_has_header_messages_and_tool_blocks() {
        let md = render(&session());
        assert!(md.starts_with(EXPORT_MARKER));
        assert!(md.contains("# Fix the build\n"));
        assert!(md.contains("- Session: `0123456789abcdef`"));
        assert!(md.contains("- Directory: `/work/proj`"));
        assert!(md.contains("- Started: 2025-10-09 08:53 UTC"));
        assert!(md.contains("## User\n\nFix the build\n"));
        assert!(md.contains("## Assistant\n\nLooking.\n"));
        assert!(md.contains("**Tool call:** `read_file`"));
        assert!(md.contains("\"path\": \"a.rs\""));
        assert!(md.contains("**Tool result:** `read_file`"));
        assert!(!md.contains("secret plan"));
    }

    #[test]
    fn time_formats_as_utc() {
        let mut s = session();
        s.created_at = 0;
        s.updated_at = 1_709_164_800;
        let md = render(&s);
        assert!(md.contains("- Started: 1970-01-01 00:00 UTC"), "{md}");
        // A leap day.
        assert!(md.contains("- Updated: 2024-02-29 00:00 UTC"), "{md}");
    }

    #[test]
    fn images_are_named_in_the_markdown_and_never_embedded() {
        let image = ImageRef {
            hash: "c".repeat(64),
            media_type: "image/jpeg".into(),
            bytes: 212 * 1024,
            width: 1568,
            height: 980,
            name: Some("Image #1".into()),
            original: None,
        };
        let mut record = session();
        record.messages.push(TranscriptMessage::new(
            Role::User,
            vec![
                ContentBlock::Image(image.clone()),
                ContentBlock::Text {
                    text: "look at [Image #1]".into(),
                },
            ],
        ));
        record.messages.push(TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "p1".into(),
                output: "[image file logo.png]".into(),
                is_error: false,
                tool_name: Some("read_file".into()),
                input: None,
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: vec![ImageRef {
                    name: Some("logo.png".into()),
                    ..image
                }],
            }],
        ));
        let md = render(&record);
        assert!(
            md.contains("**Image:** Image #1 (1568x980 jpeg, 212 KB)"),
            "{md}"
        );
        assert!(
            md.contains("**Image:** logo.png (1568x980 jpeg, 212 KB)"),
            "{md}"
        );
        assert!(!md.contains(&"c".repeat(64)), "the hash stays out");
    }

    #[test]
    fn a_tool_result_with_backticks_gets_a_longer_fence() {
        let md = render(&session());
        assert!(md.contains("````\nfn main() {}\n```\nnested fence\n```\n````\n"));
    }

    /// A call the user edited at the approval ran with another input than the
    /// tool_use holds. The export shows the one that ran.
    #[test]
    fn an_edited_call_shows_the_input_it_ran_with() {
        let mut s = session();
        let long = "echo ".to_string() + &"y".repeat(600);
        s.messages.push(TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "t3".into(),
                name: "shell".into(),
                input: serde_json::json!({"command": "echo original"}),
                preview: None,
            }],
        ));
        s.messages.push(TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "t3".into(),
                output: "done".into(),
                is_error: false,
                tool_name: Some("shell".into()),
                input: Some(serde_json::json!({"command": long})),
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        ));
        let md = render(&s);
        assert!(md.contains("**Ran with the user's edited input:** `shell`"));
        assert!(md.contains(&"y".repeat(600)));
        // The unedited call of the fixture says nothing of the kind.
        assert_eq!(md.matches("edited input").count(), 1);
    }

    #[test]
    fn long_tool_output_is_cut_with_a_note() {
        let mut s = session();
        s.messages.push(TranscriptMessage::new(
            Role::Tool,
            vec![ContentBlock::ToolResult {
                tool_use_id: "t2".into(),
                output: "x".repeat(TOOL_TEXT_MAX + 50),
                is_error: true,
                tool_name: None,
                input: None,
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        ));
        let md = render(&s);
        assert!(md.contains("[... 50 more characters omitted]"));
        assert!(md.contains("**Tool result:** `tool` (error)"));
    }

    /// A user's module replaces the component's, and a text without the
    /// marker still starts with it, so the next export may replace the file.
    #[test]
    fn a_module_in_the_config_dir_changes_the_format() {
        let config = rb_testing::TestDir::new();
        let module = config.create_dir("lua/rb/export");
        std::fs::write(
            module.join("markdown.lua"),
            "return { render = function(s) return 'title: ' .. s.title .. ' ' .. #s.messages end }",
        )
        .unwrap();
        let md = render_markdown(&bundled(), Some(config.path()), &session()).unwrap();
        assert_eq!(md, format!("{EXPORT_MARKER}\n\ntitle: Fix the build 3"));
    }

    #[test]
    fn a_renderer_that_fails_or_returns_no_text_is_an_error_that_says_so() {
        let config = rb_testing::TestDir::new();
        let module = config.create_dir("lua/rb/export");
        for (source, expect) in [
            ("return { render = function() error('boom') end }", "boom"),
            (
                "return { render = function() return 4 end }",
                "must return a string",
            ),
            ("return {}", "render"),
        ] {
            std::fs::write(module.join("markdown.lua"), source).unwrap();
            let error = render_markdown(&bundled(), Some(config.path()), &session())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expect), "{source}: {error}");
        }
    }

    #[test]
    fn an_integer_above_i64_max_keeps_its_digits_and_a_media_type_loses_every_prefix() {
        let mut s = session();
        s.messages.push(TranscriptMessage::new(
            Role::Assistant,
            vec![ContentBlock::ToolUse {
                id: "big".into(),
                name: "shell".into(),
                input: serde_json::from_str(r#"{"n": 18446744073709551615, "m": -1}"#).unwrap(),
                preview: None,
            }],
        ));
        s.messages.push(TranscriptMessage::new(
            Role::User,
            vec![ContentBlock::Image(ImageRef {
                hash: "d".repeat(64),
                media_type: "image/image/png".into(),
                bytes: 900,
                width: 1,
                height: 2,
                name: None,
                original: None,
            })],
        ));
        let md = render(&s);
        assert!(md.contains("\"n\": 18446744073709551615"), "{md}");
        assert!(md.contains("**Image:** image (1x2 png, 900 B)"), "{md}");
    }

    /// Trailing white space is cut in one pass: a megabyte of it is not slow.
    #[test]
    fn a_long_run_of_trailing_white_space_is_cut_fast() {
        let mut s = session();
        s.messages.push(TranscriptMessage::assistant_text(format!(
            "end{}",
            " \u{3000}\n".repeat(300_000)
        )));
        let md = render(&s);
        assert!(
            md.ends_with("end\n\n"),
            "{:?}",
            &md[md.len().saturating_sub(20)..]
        );
    }
}
