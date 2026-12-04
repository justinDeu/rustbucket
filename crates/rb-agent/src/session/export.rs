//! `/export` and `rustbucket sessions export`: a session transcript as Markdown or
//! JSON lines. This file writes the files and dumps the JSON lines. The
//! Markdown is rendered by Lua: the `export` runtime component's
//! `rb.export.markdown` (`rb_script::export`), so a user can change it.

use crate::session::SessionRecord;
use crate::session::text;
use anyhow::{Context, Result, bail};
use rb_schema::SESSION_FORMAT_VERSION;
use rb_schema::session::ExportFormat;
use rb_schema::transcript::TranscriptMessage;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// First line of every export. A later export may replace a file that
/// starts with it and refuses to replace any other file.
pub const EXPORT_MARKER: &str = "<!-- rustbucket export -->";
/// What every JSON lines export starts with, as the first line does.
pub const JSONL_MARKER: &str = r#"{"type":"session","export":"rustbucket""#;

/// The record as the Lua side reads it: `rb.session.transcript()` and the
/// argument of `rb.export.markdown.render`. The session's header fields and
/// its messages as the transcript types of `rb-schema` serialize them, with
/// `title` already the name to show.
pub fn transcript_json(record: &SessionRecord) -> serde_json::Value {
    serde_json::json!({
        "id": record.id,
        "title": text::display_title(record.title.as_ref(), &record.messages),
        "working_dir": record.working_dir,
        "provider_name": record.provider_name,
        "model_name": record.model_name,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "messages": record.messages,
    })
}

/// [`transcript_json`] for the Markdown renderer: each `tool_use` and
/// `tool_result` block that has an `input` also carries `input_text`, the
/// input as pretty JSON. Lua numbers are doubles, so an integer above
/// `i64::MAX` would print as a float from the Lua side; the text keeps it as
/// it was.
pub fn export_json(record: &SessionRecord) -> serde_json::Value {
    let mut value = transcript_json(record);
    let blocks = value["messages"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter_map(|message| message["content"].as_array_mut())
        .flatten();
    for block in blocks {
        let is_call = matches!(block["type"].as_str(), Some("tool_use" | "tool_result"));
        if is_call && let Some(input) = block.get("input").cloned() {
            let text = serde_json::to_string_pretty(&input).unwrap_or_default();
            block["input_text"] = serde_json::Value::String(text);
        }
    }
    value
}

#[derive(Serialize)]
struct SessionLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    export: &'static str,
    format_version: u32,
    /// The record without its messages: ids, times, model, directory,
    /// usage, cost, title and lineage.
    session: &'a serde_json::Value,
}

#[derive(Serialize)]
struct MessageLine<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: &'a TranscriptMessage,
}

/// The session as JSON lines: one `session` line, then a `message` line for
/// each transcript message, oldest first. The values are the transcript
/// types of `rb-schema`, which keep their shape across versions, not the
/// records of the session log, which are a storage format.
pub fn to_jsonl(record: &SessionRecord) -> String {
    let meta = record.meta_json();
    let mut out = String::new();
    let head = SessionLine {
        kind: "session",
        export: "rustbucket",
        format_version: SESSION_FORMAT_VERSION,
        session: &meta,
    };
    // These types serialize without error: no maps with non-string keys.
    out.push_str(&serde_json::to_string(&head).unwrap_or_default());
    out.push('\n');
    for message in &record.messages {
        let line = MessageLine {
            kind: "message",
            message,
        };
        out.push_str(&serde_json::to_string(&line).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// `<title slug>-<first 8 of the id>.md`, or `.jsonl`.
pub fn default_file_name(record: &SessionRecord, format: ExportFormat) -> String {
    let mut slug = String::new();
    for c in text::display_title(record.title.as_ref(), &record.messages).chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "session" } else { slug };
    let short: String = record.id.chars().take(8).collect();
    format!("{slug}-{short}.{}", format.extension())
}

fn resolve_target(
    record: &SessionRecord,
    format: ExportFormat,
    default_dir: &Path,
    requested: Option<&str>,
) -> PathBuf {
    let base = record
        .working_dir
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let Some(requested) = requested.map(str::trim).filter(|p| !p.is_empty()) else {
        return default_dir.join(default_file_name(record, format));
    };
    let path = match requested.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(requested)),
        None => PathBuf::from(requested),
    };
    let path = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    if path.is_dir() || requested.ends_with('/') {
        path.join(default_file_name(record, format))
    } else {
        path
    }
}

/// Write `record` in `format` and return the path written. `requested`
/// names the file, or a directory to put the default name in. Relative
/// paths start at the session's working directory. With no `requested`
/// the file goes in `default_dir`, never the working directory, which is
/// usually a repository. An existing file is replaced only when an earlier
/// export wrote it. `text` is the export already rendered: [`to_jsonl`] for
/// JSON lines, the Lua renderer's output for Markdown, which starts with
/// [`EXPORT_MARKER`].
pub async fn write_export(
    record: &SessionRecord,
    format: ExportFormat,
    default_dir: &Path,
    requested: Option<&str>,
    text: &str,
) -> Result<PathBuf> {
    let target = resolve_target(record, format, default_dir, requested);
    write_to(format, &target, text)
        .await
        .with_context(|| format!("cannot write the export to {}", target.display()))?;
    Ok(absolute(&target))
}

async fn write_to(format: ExportFormat, target: &Path, text: &str) -> Result<()> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let marker = match format {
        ExportFormat::Markdown => EXPORT_MARKER,
        ExportFormat::Jsonl => JSONL_MARKER,
    };
    match tokio::fs::File::open(target).await {
        Ok(file) => {
            if !starts_with_marker(file, marker).await {
                bail!("the file exists and is not a rustbucket export, so it was left alone");
            }
            tokio::fs::write(target, text).await?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use tokio::io::AsyncWriteExt;
            // create_new: a file that appears between the check and the
            // write is not overwritten.
            let mut file = tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)
                .await?;
            file.write_all(text.as_bytes()).await?;
            file.flush().await?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

async fn starts_with_marker(mut file: tokio::fs::File, marker: &str) -> bool {
    use tokio::io::AsyncReadExt;
    let mut head = vec![0u8; marker.len()];
    file.read_exact(&mut head).await.is_ok() && head == marker.as_bytes()
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::{ContentBlock, Role};

    /// What a Markdown renderer hands back: the marker, then the messages.
    /// The files these tests write do not depend on the rest.
    fn md(record: &SessionRecord) -> String {
        format!("{EXPORT_MARKER}\n\n{:?}\n", record.messages)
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

    #[test]
    fn default_name_is_a_slug_and_a_short_id() {
        assert_eq!(
            default_file_name(&session(), ExportFormat::Markdown),
            "fix-the-build-01234567.md"
        );
        let mut blank = SessionRecord::new("p", "m", "/w");
        blank.id = "abcdefghijkl".into();
        assert_eq!(
            default_file_name(&blank, ExportFormat::Markdown),
            "untitled-abcdefgh.md"
        );
    }

    #[tokio::test]
    async fn writes_to_the_default_dir_and_leaves_the_working_dir_alone() {
        let work = tempfile::tempdir().unwrap();
        let exports = tempfile::tempdir().unwrap();
        let default_dir = exports.path().join("exports");
        let mut s = session();
        s.working_dir = Some(work.path().to_string_lossy().into_owned());
        let path = write_export(&s, ExportFormat::Markdown, &default_dir, None, &md(&s))
            .await
            .unwrap();
        assert_eq!(path, default_dir.join("fix-the-build-01234567.md"));
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.starts_with(EXPORT_MARKER));
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_relative_path_starts_at_the_working_dir_and_makes_parents() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session();
        s.working_dir = Some(dir.path().to_string_lossy().into_owned());
        let path = write_export(
            &s,
            ExportFormat::Markdown,
            dir.path(),
            Some("notes/out.md"),
            &md(&s),
        )
        .await
        .unwrap();
        assert_eq!(path, dir.path().join("notes/out.md"));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn a_directory_gets_the_default_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("exports");
        std::fs::create_dir(&out).unwrap();
        let path = write_export(
            &session(),
            ExportFormat::Markdown,
            dir.path(),
            Some(out.to_str().unwrap()),
            &md(&session()),
        )
        .await
        .unwrap();
        assert_eq!(path, out.join("fix-the-build-01234567.md"));
    }

    #[tokio::test]
    async fn refuses_to_replace_a_file_it_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("main.rs");
        std::fs::write(&target, "fn main() {}").unwrap();
        let err = write_export(
            &session(),
            ExportFormat::Markdown,
            dir.path(),
            Some(target.to_str().unwrap()),
            &md(&session()),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not a rustbucket export"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "fn main() {}");
    }

    #[tokio::test]
    async fn a_failed_write_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, "x").unwrap();
        let target = blocker.join("sub/out.md");
        let err = write_export(
            &session(),
            ExportFormat::Markdown,
            dir.path(),
            Some(target.to_str().unwrap()),
            &md(&session()),
        )
        .await
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("cannot write the export to"), "{message}");
        assert!(message.contains("sub/out.md"), "{message}");
    }

    #[tokio::test]
    async fn replaces_its_own_earlier_export() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.md");
        let mut s = session();
        write_export(
            &s,
            ExportFormat::Markdown,
            dir.path(),
            Some(target.to_str().unwrap()),
            &md(&s),
        )
        .await
        .unwrap();
        s.messages.push(TranscriptMessage::assistant_text("Done."));
        write_export(
            &s,
            ExportFormat::Markdown,
            dir.path(),
            Some(target.to_str().unwrap()),
            &md(&s),
        )
        .await
        .unwrap();
        assert!(std::fs::read_to_string(&target).unwrap().contains("Done."));
    }

    // The golden files are what the exports of `session()` look like. A
    // change to either format shows up as a diff of the file. To accept one,
    // run the test with `UPDATE_GOLDEN=1`.
    fn check_golden(name: &str, actual: &str) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/session/testdata")
            .join(name);
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            std::fs::write(&path, actual).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("golden file {}: {e}", path.display()));
        assert_eq!(actual, expected, "{name} differs from the export");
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

    #[test]
    fn the_jsonl_export_of_a_fixture_session_matches_its_golden() {
        check_golden("export_fixture.jsonl", &to_jsonl(&pinned()));
    }

    #[test]
    fn jsonl_has_a_session_line_then_a_line_per_message() {
        let mut s = session();
        s.title = Some(rb_schema::session::SessionTitle::user("Build fix"));
        let text = to_jsonl(&s);
        assert!(text.starts_with(JSONL_MARKER), "{text}");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1 + s.messages.len());
        assert_eq!(lines[0]["format_version"], SESSION_FORMAT_VERSION);
        assert_eq!(lines[0]["session"]["id"], "0123456789abcdef");
        assert_eq!(lines[0]["session"]["title"]["text"], "Build fix");
        assert!(lines[0]["session"].get("messages").is_none());
        assert_eq!(lines[1]["type"], "message");
        assert_eq!(lines[1]["message"]["id"], s.messages[0].id.as_str());
        // Reasoning stays in the data: it is a transcript, not a document.
        assert_eq!(lines[2]["message"]["content"][0]["type"], "thinking");
        // Every line round-trips into the transcript types.
        for (line, message) in lines[1..].iter().zip(&s.messages) {
            let back: TranscriptMessage = serde_json::from_value(line["message"].clone()).unwrap();
            assert_eq!(back.id, message.id);
        }
    }

    #[tokio::test]
    async fn a_jsonl_export_gets_its_own_extension_and_replaces_only_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("exports");
        let path = write_export(
            &session(),
            ExportFormat::Jsonl,
            &out,
            None,
            &to_jsonl(&session()),
        )
        .await
        .unwrap();
        assert_eq!(path, out.join("fix-the-build-01234567.jsonl"));
        let mut s = session();
        s.messages.push(TranscriptMessage::assistant_text("Done."));
        write_export(&s, ExportFormat::Jsonl, &out, None, &to_jsonl(&s))
            .await
            .unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("Done."));

        // A JSON file of another kind is left alone.
        let other = dir.path().join("data.jsonl");
        std::fs::write(&other, "{\"a\":1}\n").unwrap();
        let err = write_export(
            &s,
            ExportFormat::Jsonl,
            dir.path(),
            other.to_str(),
            &to_jsonl(&s),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not a rustbucket export"));
        // A Markdown export is not a JSON lines one.
        let md = write_export(&s, ExportFormat::Markdown, &out, None, &md(&s))
            .await
            .unwrap();
        let err = write_export(
            &s,
            ExportFormat::Jsonl,
            dir.path(),
            md.to_str(),
            &to_jsonl(&s),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("not a rustbucket export"));
    }
}
