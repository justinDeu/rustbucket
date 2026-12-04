//! What a server returns, as the model reads it.
//!
//! Text stays text. An image in a tool result goes back to the host as
//! [`ToolImage`] bytes, which it stores in the session's blob store and
//! sends to a model that can see. One the host cannot take (an SVG, a
//! corrupt file) it saves beside the spilled output, so no image is lost.
//! Audio, binary resources and the images of
//! prompts and resources are saved under the session's tool-output
//! directory, which `read_file` can always read, and the model gets a line
//! with the path and type. A structured result with no text copy becomes
//! compact JSON. The executor caps and spills the text as it does for every
//! tool.

use base64::Engine as _;
use rb_tools::ToolImage;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Where binary content is saved, and the name it is saved under.
pub(crate) struct MediaDir<'a> {
    pub dir: &'a Path,
    /// Distinguishes the files of one call from another's.
    pub stem: &'a str,
}

/// The text of a list of MCP content blocks, saving binary ones. Returns
/// the text and whether any block held text. With `images`, an image block
/// is collected there and named in the text instead of saved.
pub(crate) fn render_blocks(
    blocks: &[Value],
    media: &MediaDir<'_>,
    mut images: Option<&mut Vec<ToolImage>>,
) -> (String, bool) {
    let mut parts = Vec::new();
    let mut had_text = false;
    for (index, block) in blocks.iter().enumerate() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                had_text = true;
                parts.push(str_field(block, "text").to_string());
            }
            "image" => {
                let mime = str_field(block, "mimeType");
                let data = str_field(block, "data");
                match images.as_deref_mut() {
                    Some(images) => parts.push(collect_image(mime, data, index, images)),
                    None => parts.push(save_binary(kind, mime, data, index, media)),
                }
            }
            "audio" => {
                let mime = str_field(block, "mimeType");
                let data = str_field(block, "data");
                parts.push(save_binary(kind, mime, data, index, media));
            }
            "resource_link" => {
                let mut line = format!(
                    "[resource link: {} {}",
                    str_field(block, "name"),
                    str_field(block, "uri")
                );
                if let Some(mime) = block.get("mimeType").and_then(Value::as_str) {
                    line.push_str(&format!(" ({mime})"));
                }
                line.push(']');
                parts.push(line);
            }
            "resource" => {
                let resource = block.get("resource").cloned().unwrap_or(Value::Null);
                parts.push(render_resource(&resource, index, media));
            }
            _ => parts.push(format!("[content of type \"{kind}\" left out]")),
        }
    }
    (parts.join("\n"), had_text)
}

/// One embedded resource: its text under a header with the URI, or the path
/// it was saved to.
pub(crate) fn render_resource(resource: &Value, index: usize, media: &MediaDir<'_>) -> String {
    let uri = str_field(resource, "uri");
    if let Some(text) = resource.get("text").and_then(Value::as_str) {
        return format!("<resource uri=\"{uri}\">\n{text}\n</resource>");
    }
    let mime = resource
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let blob = str_field(resource, "blob");
    format!(
        "{} (resource {uri})",
        save_binary("resource", mime, blob, index, media)
    )
}

fn str_field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Take an image block's bytes for the host. The text names it.
fn collect_image(mime: &str, data: &str, index: usize, images: &mut Vec<ToolImage>) -> String {
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
        Ok(bytes) => bytes,
        Err(e) => return format!("[image ({mime}) could not be decoded: {e}]"),
    };
    let size = bytes.len();
    images.push(ToolImage {
        name: Some(format!("MCP image {}", index + 1)),
        media_type: mime.to_string(),
        data: bytes,
    });
    format!("[image attached ({mime}, {size} bytes)]")
}

fn save_binary(kind: &str, mime: &str, data: &str, index: usize, media: &MediaDir<'_>) -> String {
    let bytes = match base64::engine::general_purpose::STANDARD.decode(data.trim()) {
        Ok(bytes) => bytes,
        Err(e) => return format!("[{kind} ({mime}) could not be decoded: {e}]"),
    };
    let path = media.dir.join(format!(
        "mcp-{}-{index}.{}",
        safe_stem(media.stem),
        extension(mime)
    ));
    match write(&path, &bytes) {
        Ok(()) => format!(
            "[{kind} saved to {} ({mime}, {} bytes)]",
            path.display(),
            bytes.len()
        ),
        Err(e) => format!(
            "[{kind} ({mime}, {} bytes) could not be saved: {e}]",
            bytes.len()
        ),
    }
}

fn write(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, bytes)
}

/// A call id as part of a file name: nothing that leaves the directory.
fn safe_stem(stem: &str) -> String {
    stem.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "application/pdf" => "pdf",
        "application/json" => "json",
        _ if mime.starts_with("text/") => "txt",
        _ => "bin",
    }
}

/// A `tools/call` result as a tool output.
pub(crate) fn tool_output(result: &Value, media: &MediaDir<'_>) -> rb_tools::ToolOutput {
    let blocks = result
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut images = Vec::new();
    let (mut text, had_text) = render_blocks(&blocks, media, Some(&mut images));
    let structured = result.get("structuredContent").filter(|v| !v.is_null());
    let mut display = None;
    match structured {
        Some(value) if !had_text => {
            let json = serde_json::to_string(value).unwrap_or_default();
            if text.is_empty() {
                text = json;
            } else {
                text = format!("{text}\n{json}");
            }
        }
        Some(value) => display = Some(serde_json::json!({ "structured": value })),
        None => {}
    }
    if text.is_empty() {
        text = "(no output)".to_string();
    }
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
    let mut output = if is_error {
        rb_tools::ToolOutput::error(text)
    } else {
        rb_tools::ToolOutput::ok(text)
    };
    output.display = display;
    output.images = images;
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn media(dir: &Path) -> MediaDir<'_> {
        MediaDir {
            dir,
            stem: "call/1",
        }
    }

    #[test]
    fn text_blocks_join_and_is_error_carries_over() {
        let dir = tempfile::tempdir().unwrap();
        let out = tool_output(
            &json!({"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}], "isError": true}),
            &media(dir.path()),
        );
        assert_eq!(out.text, "a\nb");
        assert!(out.is_error);
    }

    #[test]
    fn structured_content_alone_becomes_json_and_beside_text_goes_to_display() {
        let dir = tempfile::tempdir().unwrap();
        let alone = tool_output(
            &json!({"content": [], "structuredContent": {"n": 1}}),
            &media(dir.path()),
        );
        assert_eq!(alone.text, r#"{"n":1}"#);
        assert_eq!(alone.display, None);
        let both = tool_output(
            &json!({"content": [{"type": "text", "text": "{\"n\":1}"}], "structuredContent": {"n": 1}}),
            &media(dir.path()),
        );
        assert_eq!(both.text, r#"{"n":1}"#);
        assert_eq!(both.display, Some(json!({"structured": {"n": 1}})));
    }

    #[test]
    fn a_tool_result_image_goes_back_as_bytes_and_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG fake");
        let out = tool_output(
            &json!({"content": [{"type": "image", "data": data, "mimeType": "image/png"}]}),
            &media(dir.path()),
        );
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
        assert_eq!(out.images[0].data, b"\x89PNG fake");
        assert!(out.text.contains("image attached"), "{}", out.text);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_image_in_a_prompt_is_saved_and_the_model_gets_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG fake");
        let blocks = [json!({"type": "image", "data": data, "mimeType": "image/png"})];
        let (text, _) = render_blocks(&blocks, &media(dir.path()), None);
        let path = dir.path().join("mcp-call_1-0.png");
        assert_eq!(std::fs::read(&path).unwrap(), b"\x89PNG fake");
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(text.contains("image/png"));
    }

    #[test]
    fn audio_in_a_tool_result_is_still_saved() {
        let dir = tempfile::tempdir().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(b"RIFF fake");
        let out = tool_output(
            &json!({"content": [{"type": "audio", "data": data, "mimeType": "audio/wav"}]}),
            &media(dir.path()),
        );
        assert!(out.images.is_empty());
        assert_eq!(
            std::fs::read(dir.path().join("mcp-call_1-0.wav")).unwrap(),
            b"RIFF fake"
        );
    }

    #[test]
    fn resources_and_links_read_as_lines() {
        let dir = tempfile::tempdir().unwrap();
        let out = tool_output(
            &json!({"content": [
                {"type": "resource_link", "uri": "file:///a", "name": "a", "mimeType": "text/plain"},
                {"type": "resource", "resource": {"uri": "mem://x", "text": "hello"}},
                {"type": "mystery"},
            ]}),
            &media(dir.path()),
        );
        assert_eq!(
            out.text,
            "[resource link: a file:///a (text/plain)]\n<resource uri=\"mem://x\">\nhello\n</resource>\n[content of type \"mystery\" left out]"
        );
    }

    #[test]
    fn an_empty_result_says_so() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            tool_output(&json!({"content": []}), &media(dir.path())).text,
            "(no output)"
        );
    }
}
