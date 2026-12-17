//! Images through the whole stack: `--image`, `read_file` on a picture,
//! downscale on ingest, the blob store, a text-only model, and a resumed
//! session. Each dialect gets the picture in the form its API takes.

use crate::harness::{Env, Script, Wire, per_dialect};
use base64::Engine as _;
use image::{DynamicImage, GenericImageView, ImageFormat};
use rb_schema::transcript::ContentBlock;
use serde_json::{Value, json};

per_dialect!(
    an_image_flag_reaches_the_model_as_a_picture,
    read_file_on_a_picture_shows_it_to_the_model,
);

/// A PNG of `width` x `height` that does not compress well.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    let image = image::RgbImage::from_fn(width, height, |_, _| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        image::Rgb([(state >> 24) as u8, (state >> 16) as u8, (state >> 8) as u8])
    });
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(image)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
        .unwrap();
    out
}

/// A PNG of `width` x `height` with smooth gradients, as a screenshot is:
/// it shrinks to a few hundred KB without losing its pixels to the floor.
fn smooth_png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([
            (x * 255 / width) as u8,
            (y * 255 / height) as u8,
            ((x / 8 + y / 8) % 256) as u8,
        ])
    });
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(image)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
        .unwrap();
    out
}

/// Every picture a request body carries, as the dialect writes it: its media
/// type and its bytes.
fn pictures(body: &Value) -> Vec<(String, Vec<u8>)> {
    fn walk(value: &Value, out: &mut Vec<(String, Vec<u8>)>) {
        match value {
            Value::Object(map) => {
                let from_url = |url: &str| {
                    let rest = url.strip_prefix("data:")?;
                    let (kind, data) = rest.split_once(";base64,")?;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .ok()?;
                    Some((kind.to_string(), bytes))
                };
                match map.get("type").and_then(Value::as_str) {
                    // Anthropic.
                    Some("image") => {
                        let source = &map["source"];
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(source["data"].as_str().unwrap_or_default())
                            .unwrap();
                        out.push((source["media_type"].as_str().unwrap().to_string(), bytes));
                    }
                    // Chat Completions.
                    Some("image_url") => {
                        out.extend(map["image_url"]["url"].as_str().and_then(from_url));
                    }
                    // Responses.
                    Some("input_image") => {
                        out.extend(map["image_url"].as_str().and_then(from_url));
                    }
                    _ => {}
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(body, &mut out);
    out
}

/// The files in a session's blob directory.
fn blobs(env: &Env, session_id: &str) -> Vec<std::path::PathBuf> {
    let sessions = env.data_dir.join("sessions");
    let dir = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(Result::ok)
        .map(|workspace| workspace.path().join(session_id).join("blobs"))
        .find(|dir| dir.is_dir());
    dir.map(|dir| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect()
    })
    .unwrap_or_default()
}

async fn an_image_flag_reaches_the_model_as_a_picture(wire: Wire) {
    let env = Env::with_wire(Script::new().text("it is a logo"), wire).await;
    let picture = png(40, 30);
    std::fs::write(env.work_dir.join("logo.png"), &picture).unwrap();

    let out = env
        .rb(&[
            "run",
            "--image",
            "logo.png",
            "--output-format",
            "json",
            "what is this?",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();

    // The small picture goes as it is.
    let requests = env.server.requests();
    let sent = pictures(&requests[0]);
    assert_eq!(sent.len(), 1, "{}", requests[0]);
    assert_eq!(sent[0].0, "image/png");
    assert_eq!(sent[0].1, picture);
    assert!(requests[0].to_string().contains("[Image: logo.png]"));

    // The transcript holds a reference, and the bytes sit in the blob store.
    let record = env.store().peek(&session_id).await.expect("session");
    let image = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::Image(image) => Some(image.clone()),
            _ => None,
        })
        .expect("an image block in the user message");
    assert_eq!((image.width, image.height), (40, 30));
    assert_eq!(image.name.as_deref(), Some("logo.png"));
    assert!(image.original.is_none());
    let stored = blobs(&env, &session_id);
    assert_eq!(stored.len(), 1);
    assert_eq!(std::fs::read(&stored[0]).unwrap(), picture);
}

async fn read_file_on_a_picture_shows_it_to_the_model(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("r1", "read_file", json!({ "path": "shot.png" }))
            .text("a blue square"),
        wire,
    )
    .await;
    let picture = png(24, 24);
    env.write_file("placeholder.txt", "x");
    std::fs::write(env.work_dir.join("shot.png"), &picture).unwrap();

    let out = env
        .rb(&[
            "run",
            "--dangerous",
            "--output-format",
            "json",
            "look at shot.png",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();

    let requests = env.server.requests();
    let last = requests.last().expect("a request");
    let sent = pictures(last);
    assert_eq!(sent.len(), 1, "{last}");
    assert_eq!(sent[0].1, picture);

    let record = env.store().peek(&session_id).await.expect("session");
    let result_images = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_use_id,
                images,
                output,
                ..
            } if tool_use_id == "r1" => Some((images.clone(), output.clone())),
            _ => None,
        })
        .expect("the read_file result");
    assert_eq!(result_images.0.len(), 1);
    assert!(result_images.1.contains("shot.png"), "{}", result_images.1);
    assert_eq!(blobs(&env, &session_id).len(), 1);
}

/// A picture over the provider's edge is shrunk on its way in, the original
/// is kept in the blob store, and the model gets the smaller one. The edge
/// is the provider's: 1568 px for Anthropic, 2000 for OpenAI. Nothing is
/// stored past 2000, so a switch of provider never leaves an image past what
/// Anthropic takes in bulk.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_picture_is_downscaled_to_the_providers_edge_and_the_original_kept() {
    for (wire, edge) in [(Wire::AnthropicMessages, 1568), (Wire::OpenAiChat, 2000)] {
        let env = Env::with_wire(Script::new().text("seen"), wire).await;
        let original = smooth_png(2400, 1600);
        std::fs::write(env.work_dir.join("big.png"), &original).unwrap();

        let out = env
            .rb(&["run", "-i", "big.png", "--output-format", "json", "look"])
            .await;
        assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
        let session_id = out.json()["session_id"].as_str().unwrap().to_string();

        let requests = env.server.requests();
        let sent = pictures(&requests[0]);
        assert_eq!(sent.len(), 1);
        let decoded = image::load_from_memory(&sent[0].1).unwrap();
        let (w, h) = decoded.dimensions();
        assert_eq!(w.max(h), edge, "{wire:?}");
        assert!(sent[0].1.len() <= 500 * 1024, "{} bytes", sent[0].1.len());
        assert!(sent[0].1.len() < original.len());

        let record = env.store().peek(&session_id).await.expect("session");
        let image = record
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .find_map(|b| match b {
                ContentBlock::Image(image) => Some(image.clone()),
                _ => None,
            })
            .unwrap();
        let kept = image.original.expect("the original is kept");
        assert_eq!((kept.width, kept.height), (2400, 1600));
        // The sent copy and the original: two blobs, and the original is
        // byte for byte what the user gave.
        let stored = blobs(&env, &session_id);
        assert_eq!(stored.len(), 2);
        let original_blob = stored
            .iter()
            .find(|p| p.file_name().unwrap().to_str().unwrap() == kept.hash)
            .expect("the original's blob");
        assert_eq!(std::fs::read(original_blob).unwrap(), original);
    }
}

/// The same picture attached twice is one blob, and both blocks name it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_picture_attached_twice_is_stored_once() {
    let env = Env::new(Script::new().text("two of the same")).await;
    std::fs::write(env.work_dir.join("a.png"), png(20, 20)).unwrap();
    std::fs::copy(env.work_dir.join("a.png"), env.work_dir.join("b.png")).unwrap();

    let out = env
        .rb(&[
            "run",
            "-i",
            "a.png",
            "-i",
            "b.png",
            "--output-format",
            "json",
            "compare",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();

    assert_eq!(pictures(&env.server.requests()[0]).len(), 2);
    let record = env.store().peek(&session_id).await.expect("session");
    let hashes: Vec<String> = record
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Image(image) => Some(image.hash.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(hashes.len(), 2);
    assert_eq!(hashes[0], hashes[1]);
    assert_eq!(blobs(&env, &session_id).len(), 1);
}

/// A model that cannot read images gets one line in place of each picture,
/// from the prompt and from a tool result alike, and the session goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_text_only_model_gets_a_placeholder_for_every_picture() {
    // `glm-4.7` is a text-only model the bundled registry knows.
    let env = Env::new(
        Script::new()
            .tool("r1", "read_file", json!({ "path": "shot.png" }))
            .text("I cannot see them"),
    )
    .await;
    std::fs::write(env.work_dir.join("shot.png"), png(30, 20)).unwrap();
    std::fs::write(env.work_dir.join("logo.png"), png(10, 10)).unwrap();

    let out = env
        .rb(&[
            "run",
            "--model",
            "glm-4.7",
            "--dangerous",
            "-i",
            "logo.png",
            "--output-format",
            "json",
            "describe both",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    for request in env.server.requests() {
        assert!(pictures(&request).is_empty(), "{request}");
        assert!(!request.to_string().contains("base64"), "{request}");
    }
    let last = env.server.requests().pop().unwrap().to_string();
    assert!(
        last.contains("[Image omitted: logo.png (10x10 png"),
        "{last}"
    );
    assert!(
        last.contains("[Image omitted: shot.png (30x20 png"),
        "{last}"
    );
    assert!(last.contains("cannot read images"), "{last}");
}

/// A saved session replays its pictures from the blob store when it is
/// resumed, and a model switch to one without vision turns them into text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_session_sends_its_pictures_again_and_a_model_switch_drops_them_to_text() {
    let env = Env::new(Script::new().text("first").text("second").text("third")).await;
    let picture = png(16, 16);
    std::fs::write(env.work_dir.join("p.png"), &picture).unwrap();

    let out = env
        .rb(&[
            "run",
            "-i",
            "p.png",
            "--output-format",
            "json",
            "remember it",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();

    let out = env
        .rb(&[
            "run",
            "--resume",
            &session_id,
            "--output-format",
            "json",
            "again",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let requests = env.server.requests();
    let second = pictures(&requests[1]);
    assert_eq!(second.len(), 1, "{}", requests[1]);
    assert_eq!(second[0].1, picture);

    let out = env
        .rb(&[
            "run",
            "--resume",
            &session_id,
            "--model",
            "glm-4.7",
            "--output-format",
            "json",
            "and now",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let third = env.server.requests().pop().unwrap();
    assert!(pictures(&third).is_empty(), "{third}");
    assert!(
        third.to_string().contains("[Image omitted: p.png"),
        "{third}"
    );
}

/// A file that is not a picture stops the run before it starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_flag_naming_something_else_is_a_usage_error() {
    let env = Env::new(Script::new().text("unused")).await;
    env.write_file("notes.txt", "just words");

    let out = env.rb(&["run", "--image", "notes.txt", "hello"]).await;
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert!(
        out.stderr.contains("not a PNG, JPEG, GIF or WebP"),
        "{}",
        out.stderr
    );

    let out = env.rb(&["run", "--image", "missing.png", "hello"]).await;
    assert_eq!(out.code, Some(2), "stderr: {}", out.stderr);
    assert!(out.stderr.contains("missing.png"), "{}", out.stderr);
    assert_eq!(env.server.request_count(), 0);
}

/// An MCP tool's image result reaches the model as a picture and is kept in
/// the blob store, like any other tool's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mcp_image_result_is_attached_to_the_tool_result() {
    let picture = png(12, 12);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("from-mcp.png");
    std::fs::write(&file, &picture).unwrap();
    let env = Env::new(
        Script::new()
            .tool(
                "m1",
                "mcp__fs__picture",
                json!({ "file": file.to_str().unwrap() }),
            )
            .text("seen"),
    )
    .await;
    crate::mcp_client::configure_user_server(&env);

    let out = env
        .rb(&[
            "run",
            "--dangerous",
            "--output-format",
            "json",
            "get the picture",
        ])
        .await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    let session_id = out.json()["session_id"].as_str().unwrap().to_string();
    let last = env.server.requests().pop().unwrap();
    let sent = pictures(&last);
    assert_eq!(sent.len(), 1, "{last}");
    assert_eq!(sent[0].1, picture);
    assert_eq!(blobs(&env, &session_id).len(), 1);
}

// ---- the converter process ---------------------------------------------------
//
// The daemon decodes no picture itself. It starts `rustbucket convert-image`, which
// limits its own memory and CPU before it reads a byte, and reads one header
// line and the bytes back.

/// Start the converter with the limits `rustbucket run` would pass for Anthropic, its
/// stdin open.
fn start_image_converter() -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_rustbucket"))
        .args(["convert-image", "1568", "512000"])
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn rustbucket convert-image")
}

/// What the converter said: its header line as JSON, and the bytes after it.
async fn convert_with_helper(input: &[u8]) -> (Option<i32>, Value, Vec<u8>) {
    use tokio::io::AsyncWriteExt;
    let mut child = start_image_converter();
    let mut stdin = child.stdin.take().unwrap();
    let input = input.to_vec();
    let feed = tokio::spawn(async move {
        // The helper may stop reading at its limit: a broken pipe is fine.
        let _ = stdin.write_all(&input).await;
    });
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("the converter finished")
        .unwrap();
    let _ = feed.await;
    let split = out
        .stdout
        .iter()
        .position(|b| *b == b'\n')
        .expect("a header line");
    let header: Value = serde_json::from_slice(&out.stdout[..split]).expect("a JSON header");
    (out.status.code(), header, out.stdout[split + 1..].to_vec())
}

/// What the kernel says about a process's limits, as `(soft, hard)`.
fn limit_of(pid: u32, name: &str) -> Option<(Option<u64>, Option<u64>)> {
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).ok()?;
    let line = limits.lines().find(|line| line.starts_with(name))?;
    let mut numbers = line[name.len()..].split_whitespace().take(2).map(|word| {
        if word == "unlimited" {
            None
        } else {
            word.parse().ok()
        }
    });
    Some((numbers.next()?, numbers.next()?))
}

#[tokio::test]
async fn the_image_converter_limits_its_memory_and_cpu_before_it_reads_a_byte() {
    let mut child = start_image_converter();
    let pid = child.id().expect("pid");
    let mut seen = None;
    for _ in 0..400 {
        if let Some((Some(soft), hard)) = limit_of(pid, "Max address space") {
            seen = Some((soft, hard));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let gib = 1024 * 1024 * 1024;
    assert_eq!(seen, Some((gib, Some(gib))), "address space");
    assert_eq!(limit_of(pid, "Max cpu time"), Some((Some(30), Some(31))));
    assert_eq!(
        limit_of(pid, "Max core file size"),
        Some((Some(0), Some(0)))
    );
    child.kill().await.unwrap();
}

#[tokio::test]
async fn the_image_converter_returns_a_picture_that_fits_as_it_came() {
    let picture = png(40, 30);
    let (code, header, bytes) = convert_with_helper(&picture).await;
    assert_eq!(code, Some(0));
    assert!(header.get("Converted").is_some(), "{header}");
    assert_eq!(bytes, picture);
}

#[tokio::test]
async fn the_image_converter_refuses_what_a_provider_would_refuse_and_what_it_cannot_afford() {
    // A good header over a cut body: the one a provider answers with a 400.
    let mut cut = png(64, 48);
    cut.truncate(cut.len() / 2);
    let (code, header, bytes) = convert_with_helper(&cut).await;
    assert_eq!(code, Some(0));
    assert!(header.get("Undecodable").is_some(), "{header}");
    assert!(bytes.is_empty());

    // Over the decode limits by its header alone: nothing is decoded.
    let wide = {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::new(20_000, 1))
            .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    };
    let (_, header, _) = convert_with_helper(&wide).await;
    assert!(
        header["Undecodable"]
            .as_str()
            .unwrap()
            .contains("too large"),
        "{header}"
    );

    // Not a picture at all, and more bytes than any picture is allowed.
    let (_, header, _) = convert_with_helper(b"<svg xmlns='x'></svg>").await;
    assert_eq!(header, json!("Unsupported"));
    let (_, header, _) = convert_with_helper(&vec![0u8; 26 * 1024 * 1024]).await;
    assert!(
        header["Undecodable"]
            .as_str()
            .unwrap()
            .contains("too large"),
        "{header}"
    );
}

/// A picture the helper cannot read is a message that fails, not a daemon
/// that dies: the next message of the session goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_picture_stops_its_message_and_leaves_the_daemon_serving() {
    let env = Env::new(Script::new().text("fine")).await;
    let mut cut = png(64, 48);
    cut.truncate(cut.len() / 2);
    std::fs::write(env.work_dir.join("cut.png"), &cut).unwrap();

    let out = env.rb(&["run", "-i", "cut.png", "look at this"]).await;
    assert_ne!(out.code, Some(0), "stdout: {}", out.stdout);
    assert!(
        out.stderr.contains("cut.png") && out.stderr.contains("could not be read"),
        "{}",
        out.stderr
    );
    assert_eq!(env.server.request_count(), 0, "the model never saw it");

    // The same daemon takes a good picture afterwards.
    std::fs::write(env.work_dir.join("ok.png"), png(40, 30)).unwrap();
    let out = env.rb(&["run", "-i", "ok.png", "look at this"]).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);
    assert_eq!(env.server.request_count(), 1);
}

/// `--image` is part of the first message of a run, also when the host sends
/// more on stdin: a second message does not carry the picture again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_flag_goes_with_the_first_message_of_a_streaming_run() {
    use tokio::io::AsyncWriteExt;
    let env = Env::new(Script::new().text("one").text("two")).await;
    let picture = png(40, 30);
    std::fs::write(env.work_dir.join("logo.png"), &picture).unwrap();

    let mut child = env
        .command(&[
            "run",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "-i",
            "logo.png",
            "what is this",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("spawn rustbucket");
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{}\n", json!({"type": "user_message", "text": "and again"})).as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let out = crate::harness::collect(child).await;
    assert_eq!(out.code, Some(0), "stderr: {}", out.stderr);

    let requests = env.server.requests();
    assert_eq!(requests.len(), 2, "{out:?}");
    assert_eq!(pictures(&requests[0]).len(), 1);
    assert_eq!(
        pictures(&requests[1]).len(),
        1,
        "the second request holds the one picture of the first message"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagram_preview_reaches_vision_and_a_text_turn_has_no_preview_tool() {
    use crate::harness::Holder;
    let draft = r#"{"type":"excalidraw","version":2,"elements":[{"id":"box","type":"rectangle","x":0,"y":0,"width":120,"height":90,"boundElements":[{"id":"t","type":"text"}]},{"id":"t","type":"text","text":"UI","x":100,"y":30,"width":80,"height":30,"fontSize":24,"textAlign":"center","containerId":"box"}],"files":{}}"#;
    let scene = draft.replace(r#""x":100"#, r#""x":20"#);
    let final_scene = format!("```excalidraw\n{scene}\n```");
    let env = Env::new(
        Script::new()
            .tool("p1", "preview_excalidraw", json!({"scene":draft}))
            .tool("p2", "preview_excalidraw", json!({"scene":scene}))
            .text(&final_scene)
            .text("Text answer"),
    )
    .await;
    let daemon = env.serve().await;
    let (mut owner, id) = Holder::open(&env, None).await;
    for display in ["graphics", "unicode"] {
        owner
            .send(
                json!({"SubmitInput":{"session_id":id,"content":"Show the architecture",
            "diagrams":{"display":display,"mermaid":true,"excalidraw":true,"review":true,"tmux_blocked":display=="unicode"}}}),
            )
            .await;
        owner.until("TurnReady").await;
    }
    let requests = env.server.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[0]
            .to_string()
            .contains("Excalidraw graphics available")
    );
    assert!(
        requests[0]["tools"]
            .to_string()
            .contains("preview_excalidraw")
    );
    assert_eq!(pictures(&requests[1]).len(), 1, "{}", requests[1]);
    assert!(requests[1].to_string().contains("Draft 1 of 3"));
    assert!(
        requests[1]
            .to_string()
            .contains("extends outside its rectangle")
    );
    assert!(requests[2].to_string().contains("Draft 2 of 3"));
    let previews = pictures(&requests[2]);
    assert_eq!(previews.len(), 2);
    assert_ne!(previews[0].1, previews[1].1);
    for (_, png) in previews {
        let image = image::load_from_memory(&png).unwrap();
        assert!(image.width() <= 1000 && image.height() <= 500);
    }
    assert!(requests[3].to_string().contains("Excalidraw unavailable"));
    assert!(
        requests[3]
            .to_string()
            .contains("tmux set -p allow-passthrough on")
    );
    assert!(
        !requests[3]["tools"]
            .to_string()
            .contains("preview_excalidraw")
    );
    let record = env.store().peek(&id).await.unwrap();
    let msg = record
        .messages
        .iter()
        .find(|m| {
            m.content
                .iter()
                .any(|b| matches!(b,ContentBlock::Text{text} if text==&final_scene))
        })
        .unwrap();
    for extension in ["excalidraw", "png", "svg", "jpeg"] {
        let path = format!("result.{extension}");
        let export =
            json!({"ExportDiagram":{"session_id":id,"message_id":msg.id,"index":0,"path":path}});
        owner.send(export.clone()).await;
        owner.until("PluginNotice").await;
        let data = std::fs::read(env.work_dir.join(&path)).unwrap();
        match extension {
            "excalidraw" => assert_eq!(data, scene.as_bytes()),
            "svg" => assert!(String::from_utf8(data).unwrap().contains("<svg")),
            _ => assert!(image::load_from_memory(&data).is_ok()),
        }
        owner.send(export).await;
        owner.until("Error").await;
    }
    owner.leave().await;
    env.stop(daemon).await;
}
