//! Images in the input: a paste from the clipboard (a fake one), a dragged
//! path, an `@path.png` mention, the chips that stand for them, and what the
//! message carries when it is sent or queued. And how a picture reads in the
//! transcript.

use super::images::{MAX_ATTACHED_IMAGES, sniff_image};
use super::tests::{
    FakeClipboard, make_runtime, make_runtime_logging, queued, sent, simulate_turn_in_progress,
};
use super::*;
use crate::clipboard::ClipboardImage;
use base64::Engine as _;
use ratatui::backend::TestBackend;
use rb_ipc::{
    ContentBlock, Delivery, ImageInput, ImagePayload, Role, ServerEvent, TranscriptMessage,
};
use rb_schema::transcript::ImageRef;
use std::sync::Arc;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-pixels-pixels";
const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3, 4];

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn clipboard_with(bytes: &[u8], media_type: &str) -> Arc<FakeClipboard> {
    let clipboard = FakeClipboard::default();
    *clipboard.image.lock().unwrap() = Some(ClipboardImage {
        media_type: media_type.to_string(),
        data: bytes.to_vec(),
    });
    Arc::new(clipboard)
}

async fn submitted(
    runtime: &mut TuiRuntime,
    rx: tokio::sync::oneshot::Receiver<ClientRequest>,
) -> (String, Vec<MentionPayload>, Vec<ImagePayload>) {
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .expect("submit");
    let request = tokio::time::timeout(std::time::Duration::from_millis(500), rx)
        .await
        .expect("a request arrives")
        .expect("capture");
    match request {
        ClientRequest::SubmitInput {
            content,
            mentions,
            images,
            ..
        } => (content, mentions, uploads(images)),
        other => panic!("expected SubmitInput, got {other:?}"),
    }
}

#[tokio::test]
async fn paste_keys_attach_real_bytes_and_delete_whole_chips_around_unicode() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/jpeg");
    runtime.handle_paste("比較").await.unwrap();
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL))
        .await
        .unwrap();
    runtime.handle_paste(" \t\r\n").await.unwrap();
    runtime.clipboard_images = clipboard_with(JPEG, "image/png");
    runtime
        .handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "比較 [Image #1] \t\n[Image #2]");
    assert_eq!(runtime.surface.attachments.len(), 2);
    assert!(runtime.has_unsent_images());

    let mut terminal = ratatui::Terminal::new(TestBackend::new(72, 26)).unwrap();
    terminal.draw(|frame| runtime.draw(frame).unwrap()).unwrap();
    let buffer = terminal.backend().buffer();
    let cell = buffer.content.iter().find(|cell| {
        cell.symbol() == "[" && cell.modifier.contains(ratatui::style::Modifier::BOLD)
    });
    assert!(cell.is_some(), "the attached chip is accented");

    runtime
        .handle_key(KeyEvent::from(KeyCode::Left))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.cursor, "比較 [Image #1] \t\n".len());
    runtime
        .handle_key(KeyEvent::from(KeyCode::Delete))
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "比較 [Image #1] \t\n");
    assert_eq!(runtime.surface.attachments.len(), 1);
    let (_, _, images) = submitted(&mut runtime, rx).await;
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].data, b64(PNG));
    assert!(runtime.has_unsent_images(), "waiting for admission");
    let pending = runtime.surface.pending_submissions[0].clone();
    runtime.submission_acknowledged(&pending.session_id, &pending.client_msg_id);
    assert!(!runtime.has_unsent_images());
}

#[tokio::test]
async fn backspace_and_ctrl_c_release_images_without_leaving_a_reusable_chip() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    for key in [
        KeyEvent::from(KeyCode::Backspace),
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        runtime.handle_paste("").await.unwrap();
        assert_eq!(runtime.surface.input.text, "[Image #1]");
        runtime.handle_key(key).await.unwrap();
        assert!(runtime.surface.input.text.is_empty());
        assert!(!runtime.has_unsent_images());
    }
}

#[tokio::test]
async fn insertion_inside_a_chip_and_word_deletion_keep_it_atomic() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.handle_paste("").await.unwrap();
    runtime.surface.input.cursor = 3;
    runtime.handle_paste("  ").await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1]  ");
    runtime
        .handle_input_action(InputAction::DeleteWordBefore)
        .await
        .unwrap();
    assert!(runtime.surface.input.text.is_empty());
    assert!(!runtime.has_unsent_images());
}

#[tokio::test]
async fn a_child_message_never_picks_up_or_drops_the_parked_parent_image() {
    let (_dir, mut runtime, _log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.handle_paste("").await.unwrap();
    runtime
        .begin_child_observation("child".into())
        .await
        .unwrap();
    runtime.paste_image_action().await.unwrap();
    assert!(runtime.surface.input.text.is_empty());
    runtime.handle_paste("child request").await.unwrap();
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    assert_eq!(runtime.surface.attachments.len(), 1);
    assert!(runtime.surface.pending_submissions[0].images.is_empty());
    runtime.leave_child_observation().await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1]");
}

#[tokio::test]
async fn an_empty_bracketed_paste_reports_read_errors_without_altering_the_draft() {
    struct Broken;
    impl crate::clipboard::ClipboardImages for Broken {
        fn read_image(&self) -> Result<Option<ClipboardImage>> {
            anyhow::bail!("clipboard timed out")
        }
    }
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.handle_paste("draft").await.unwrap();
    runtime.clipboard_images = Arc::new(Broken);
    runtime.handle_paste("").await.unwrap();
    assert_eq!(runtime.surface.input.text, "draft");
    assert!(runtime.surface.attachments.is_empty());
    assert!(runtime.snapshot.daemon.status.contains("timed out"));
    assert!(format!("{:?}", runtime.snapshot.transcript.messages.last()).contains("timed out"));
}

#[tokio::test]
async fn mentions_and_pastes_share_the_image_limit_and_failure_keeps_the_draft() {
    let (dir, mut runtime, mut rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.snapshot.working_dir = Some(dir.path().to_string_lossy().into_owned());
    std::fs::write(dir.path().join("extra.png"), PNG).unwrap();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    for _ in 0..MAX_ATTACHED_IMAGES {
        runtime.handle_paste("").await.unwrap();
    }
    runtime.handle_paste(" @extra.png").await.unwrap();
    let draft = runtime.surface.input.text.clone();
    runtime
        .handle_input_action(InputAction::Submit)
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, draft);
    assert_eq!(runtime.surface.attachments.len(), MAX_ATTACHED_IMAGES);
    assert!(runtime.surface.pending_submissions.is_empty());
    assert!(rx.try_recv().is_err());
}

/// The uploads among `images`. A test of a fresh paste expects nothing else.
fn uploads(images: Vec<ImageInput>) -> Vec<ImagePayload> {
    images
        .into_iter()
        .map(|image| match image {
            ImageInput::Upload(payload) => payload,
            ImageInput::Stored(image) => panic!("a stored picture {image:?}"),
        })
        .collect()
}

fn upload(name: &str, bytes: &[u8]) -> ImageInput {
    ImageInput::Upload(ImagePayload {
        name: name.into(),
        media_type: sniff_image(bytes).expect("a picture").into(),
        data: b64(bytes),
    })
}

#[tokio::test]
async fn pasting_with_an_image_on_the_clipboard_puts_a_chip_in_the_input() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");

    // The terminal sends an empty paste when the clipboard holds a picture.
    runtime.surface.input.text = "what is wrong in".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    runtime.handle_paste("").await.expect("paste");
    assert_eq!(runtime.surface.input.text, "what is wrong in [Image #1]");
    assert_eq!(runtime.surface.attachments.len(), 1);

    runtime.surface.input.text.push('?');
    let (content, mentions, images) = submitted(&mut runtime, rx).await;
    assert_eq!(content, "what is wrong in [Image #1]?");
    assert!(mentions.is_empty());
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].name, "Image #1");
    assert_eq!(images[0].media_type, "image/png");
    assert_eq!(images[0].data, b64(PNG));
    assert!(runtime.surface.attachments.is_empty());
}

#[tokio::test]
async fn images_are_numbered_by_position_and_sent_in_the_order_of_their_chips() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.handle_paste("").await.unwrap();
    runtime.surface.input.text.push_str(" and ");
    runtime.surface.input.cursor = runtime.surface.input.text.len();
    runtime.clipboard_images = clipboard_with(JPEG, "image/jpeg");
    runtime.handle_paste("").await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1] and [Image #2]");

    // Swap the chips in the text: the pictures follow their chips.
    runtime.surface.input.text = "[Image #2] before [Image #1]".into();
    let (_, _, images) = submitted(&mut runtime, rx).await;
    let names: Vec<&str> = images.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["Image #2", "Image #1"]);
    assert_eq!(images[0].media_type, "image/jpeg");
    assert_eq!(images[1].media_type, "image/png");
}

#[tokio::test]
async fn deleting_a_chip_drops_its_picture() {
    let (_dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.handle_paste("").await.unwrap();
    runtime.surface.input.text = "never mind".into();
    let (_, _, images) = submitted(&mut runtime, rx).await;
    assert!(images.is_empty());
    assert!(runtime.surface.attachments.is_empty());
}

#[tokio::test]
async fn the_paste_key_says_what_it_found() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();

    runtime.dispatch_action(UiAction::PasteImage).await.unwrap();
    assert_eq!(runtime.snapshot.daemon.status, "no image on the clipboard");
    assert!(runtime.surface.input.text.is_empty());

    runtime.clipboard_images = clipboard_with(b"<svg></svg>", "image/svg+xml");
    runtime.dispatch_action(UiAction::PasteImage).await.unwrap();
    assert!(
        runtime
            .snapshot
            .daemon
            .status
            .contains("not a PNG, JPEG, GIF or WebP"),
        "{}",
        runtime.snapshot.daemon.status
    );
    assert!(runtime.surface.attachments.is_empty());

    runtime.clipboard_images = clipboard_with(JPEG, "image/jpeg");
    runtime.dispatch_action(UiAction::PasteImage).await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1]");
    assert_eq!(runtime.snapshot.daemon.status, "attached Image #1");
}

#[tokio::test]
async fn a_message_takes_at_most_twenty_images() {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    for _ in 0..MAX_ATTACHED_IMAGES_FOR_TEST + 3 {
        runtime.dispatch_action(UiAction::PasteImage).await.unwrap();
    }
    assert_eq!(
        runtime.surface.attachments.len(),
        MAX_ATTACHED_IMAGES_FOR_TEST
    );
    assert!(runtime.snapshot.daemon.status.contains("takes 20 images"));
}

const MAX_ATTACHED_IMAGES_FOR_TEST: usize = MAX_ATTACHED_IMAGES;

#[tokio::test]
async fn a_dragged_image_path_attaches_the_picture_and_other_paths_stay_text() {
    let (dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    let shot = dir.path().join("My Shot.png");
    std::fs::write(&shot, PNG).unwrap();
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "words").unwrap();

    // A terminal escapes the space in a dropped path.
    let dropped = shot.to_str().unwrap().replace(' ', "\\ ");
    runtime.handle_paste(&dropped).await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1]");
    assert_eq!(
        runtime.surface.attachments[0].image,
        upload("Image #1", PNG)
    );

    runtime.handle_paste(notes.to_str().unwrap()).await.unwrap();
    assert!(runtime.surface.input.text.ends_with("notes.txt"));
    assert_eq!(runtime.surface.attachments.len(), 1);
}

#[tokio::test]
async fn an_at_mention_of_an_image_file_sends_the_picture_not_a_text_mention() {
    let (dir, mut runtime, rx) = make_runtime().await;
    runtime.surface.mode = "insert".into();
    runtime.snapshot.working_dir = Some(dir.path().to_string_lossy().into_owned());
    std::fs::write(dir.path().join("logo.png"), PNG).unwrap();
    std::fs::write(dir.path().join("a.rs"), "fn main() {}\n").unwrap();

    runtime.surface.input.text = "compare @logo.png with @a.rs".into();
    let (content, mentions, images) = submitted(&mut runtime, rx).await;
    assert_eq!(content, "compare @logo.png with @a.rs");
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0].path, "a.rs");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].name, "logo.png");
    assert_eq!(images[0].data, b64(PNG));
}

#[tokio::test]
async fn a_message_sent_during_a_turn_carries_its_pictures_to_the_daemons_queue() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.handle_paste("").await.unwrap();
    simulate_turn_in_progress(&mut runtime);

    runtime
        .dispatch_action(UiAction::Input(InputAction::Queue))
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::SubmitInput {
        delivery, images, ..
    } = &requests[0]
    else {
        panic!("{requests:?}");
    };
    assert_eq!(*delivery, Delivery::Queue);
    assert_eq!(images, &[upload("Image #1", PNG)]);
    assert!(runtime.surface.attachments.is_empty());
}

#[tokio::test]
async fn a_queued_message_pulled_back_returns_with_its_pictures() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    simulate_turn_in_progress(&mut runtime);
    let mut waiting = queued("q1", 1, Delivery::Queue, "[Image #1] fix this");
    waiting.images = vec![image_ref("Image #1")];
    runtime.snapshot.queue = vec![waiting.clone()];

    // Up asks the daemon for it, and the daemon's answer puts it back.
    runtime
        .dispatch_action(UiAction::Input(InputAction::MoveUp))
        .await
        .unwrap();
    assert!(matches!(
        sent(&log).await[0],
        ClientRequest::RemoveQueued { .. }
    ));
    runtime
        .handle_server_event(ServerEvent::InputRemoved {
            session_id: "s-1".into(),
            item: waiting,
        })
        .await
        .unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1] fix this");
    assert_eq!(runtime.surface.attachments.len(), 1);

    // Sent again, the picture goes by reference: its bytes never left the
    // daemon.
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::SubmitInput { images, .. } = &requests[1] else {
        panic!("{requests:?}");
    };
    assert_eq!(images, &[ImageInput::Stored(image_ref("Image #1"))]);
}

#[tokio::test]
async fn a_message_taken_back_over_a_draft_renumbers_its_chips_instead_of_taking_the_drafts() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    // The draft holds a paste of its own under #1.
    runtime.clipboard_images = clipboard_with(JPEG, "image/jpeg");
    runtime.handle_paste("").await.unwrap();
    assert_eq!(runtime.surface.input.text, "[Image #1]");
    let mut waiting = queued("q1", 1, Delivery::Queue, "[Image #1] and [Image #1] again");
    waiting.images = vec![image_ref("Image #1")];

    runtime
        .handle_server_event(ServerEvent::InputRemoved {
            session_id: "s-1".into(),
            item: waiting,
        })
        .await
        .unwrap();
    assert_eq!(
        runtime.surface.input.text,
        "[Image #2] and [Image #2] again\n[Image #1]"
    );

    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::SubmitInput { images, .. } = &requests[0] else {
        panic!("{requests:?}");
    };
    // In the order of the chips: the taken-back message's picture, now
    // #2, then the draft's own.
    assert_eq!(
        images,
        &[
            ImageInput::Stored(image_ref("Image #2")),
            upload("Image #1", JPEG)
        ]
    );
}

/// Chip numbering restarts at 1 for each message, so two queued messages
/// both hold `[Image #1]`. Taken back one after the other, neither loses its
/// picture to the other.
#[tokio::test]
async fn two_queued_messages_taken_back_in_turn_keep_a_picture_each() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    let mut hashes = ["a".repeat(64), "b".repeat(64)].into_iter();
    for (id, text) in [("q2", "[Image #1] second"), ("q1", "[Image #1] first")] {
        let mut waiting = queued(id, 1, Delivery::Queue, text);
        let mut picture = image_ref("Image #1");
        picture.hash = hashes.next().unwrap();
        waiting.images = vec![picture];
        runtime
            .handle_server_event(ServerEvent::InputRemoved {
                session_id: "s-1".into(),
                item: waiting,
            })
            .await
            .unwrap();
    }
    assert_eq!(
        runtime.surface.input.text,
        "[Image #2] first\n[Image #1] second"
    );

    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    let requests = sent(&log).await;
    let ClientRequest::SubmitInput { images, .. } = &requests[0] else {
        panic!("{requests:?}");
    };
    let held: Vec<(&str, &str)> = images
        .iter()
        .map(|image| match image {
            ImageInput::Stored(image) => (image.name.as_deref().unwrap(), &image.hash[..1]),
            other => panic!("{other:?}"),
        })
        .collect();
    // In the order of the chips: the first message's picture (b), then the
    // second's (a), each under the number its chip has now.
    assert_eq!(held, [("Image #2", "b"), ("Image #1", "a")]);
}

#[test]
fn chips_are_found_once_each_and_only_when_whole() {
    use super::images::chips_in;
    assert_eq!(
        chips_in("[Image #2] then [Image #1] and [Image #2]"),
        [2, 1]
    );
    assert!(chips_in("[Image #] [Image #x] [Image 3] Image #4 [Image #5").is_empty());
}

/// Regression class: a chip with no picture behind it (a prompt recalled
/// from the history, a chip typed by hand) went to the model as the name of
/// a picture it never got, and nothing said so.
#[tokio::test]
async fn a_message_with_a_chip_and_no_picture_is_not_sent() {
    let (_dir, mut runtime, log) = make_runtime_logging().await;
    runtime.surface.mode = "insert".into();
    runtime.surface.input.text = "why is [Image #1] misaligned?".into();
    runtime.surface.input.cursor = runtime.surface.input.text.len();

    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();

    assert!(sent(&log).await.is_empty(), "nothing went to the daemon");
    assert_eq!(runtime.surface.input.text, "why is [Image #1] misaligned?");
    let last = runtime.snapshot.transcript.messages.last().unwrap();
    let said = format!("{:?}", last.content);
    assert!(
        said.contains("[Image #1] has no picture"),
        "the user is told: {said}"
    );

    // With the picture pasted under that chip it goes.
    runtime.clipboard_images = clipboard_with(PNG, "image/png");
    runtime.surface.input.text = String::new();
    runtime.handle_paste("").await.unwrap();
    runtime.surface.input.text = "why is [Image #1] misaligned?".into();
    runtime
        .dispatch_action(UiAction::Input(InputAction::Submit))
        .await
        .unwrap();
    assert_eq!(sent(&log).await.len(), 1);
}

#[test]
fn renumbering_never_meets_its_own_result() {
    // #1 becomes #2 while #2 becomes #3.
    let text = "[Image #1] [Image #2]";
    assert_eq!(
        super::images::renumber_chips(text, &[(1, 2), (2, 3)]),
        "[Image #2] [Image #3]"
    );
}

// ---- the transcript -------------------------------------------------------

pub(super) fn image_ref(name: &str) -> ImageRef {
    ImageRef {
        hash: "a".repeat(64),
        media_type: "image/jpeg".into(),
        bytes: 212 * 1024,
        width: 1568,
        height: 980,
        name: Some(name.into()),
        original: None,
    }
}

async fn screen(messages: Vec<TranscriptMessage>) -> String {
    let (_dir, mut runtime, _rx) = make_runtime().await;
    runtime.surface.mode = "normal".into();
    runtime.snapshot.transcript.messages = messages;
    let mut terminal = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
    terminal
        .draw(|frame| runtime.draw(frame).expect("draw ok"))
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn message(role: Role, id: &str, content: Vec<ContentBlock>) -> TranscriptMessage {
    TranscriptMessage {
        id: id.into(),
        role,
        content,
        created_at: 0,
    }
}

#[tokio::test]
async fn an_attached_picture_reads_as_a_chip_under_the_users_message() {
    let rows = screen(vec![message(
        Role::User,
        "u1",
        vec![
            ContentBlock::Image(image_ref("Image #1")),
            ContentBlock::Image(image_ref("src/logo.png")),
            ContentBlock::Text {
                text: "what is wrong in [Image #1]?".into(),
            },
        ],
    )])
    .await;
    assert!(rows.contains("what is wrong in [Image #1]?"), "{rows}");
    assert!(rows.contains("[Image #1] 1568x980 jpeg 212 KB"), "{rows}");
    assert!(
        rows.contains("[Image: src/logo.png] 1568x980 jpeg 212 KB"),
        "{rows}"
    );
}

#[tokio::test]
async fn a_read_of_a_picture_shows_its_chip_and_not_its_bytes() {
    let rows = screen(vec![
        message(
            Role::Assistant,
            "a1",
            vec![ContentBlock::ToolUse {
                id: "r1".into(),
                name: "read_file".into(),
                input: serde_json::json!({ "path": "logo.png" }),
                preview: None,
            }],
        ),
        message(
            Role::Tool,
            "t1",
            vec![ContentBlock::ToolResult {
                tool_use_id: "r1".into(),
                output: "[image file logo.png: png 2 KB. The picture is attached.]".into(),
                is_error: false,
                tool_name: Some("read_file".into()),
                input: Some(serde_json::json!({ "path": "logo.png" })),
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: vec![image_ref("logo.png")],
            }],
        ),
    ])
    .await;
    assert!(
        rows.contains("[Image: logo.png] 1568x980 jpeg 212 KB"),
        "{rows}"
    );
    assert!(!rows.contains("The picture is attached"), "{rows}");
}

#[tokio::test]
async fn diagram_draft_status_is_visible_without_the_json_or_image_chip() {
    for (failed, expected) in [
        (false, "Diagram preview sent for visual review"),
        (true, "Diagram preview failed"),
    ] {
        let rows = screen(vec![
            message(
                Role::Assistant,
                "a1",
                vec![ContentBlock::ToolUse {
                    id: "p1".into(),
                    name: "preview_excalidraw".into(),
                    input: serde_json::json!({"scene":"private draft"}),
                    preview: None,
                }],
            ),
            message(
                Role::Tool,
                "t1",
                vec![ContentBlock::ToolResult {
                    tool_use_id: "p1".into(),
                    output: "private feedback".into(),
                    is_error: failed,
                    tool_name: Some("preview_excalidraw".into()),
                    input: None,
                    display: None,
                    modified_by: Vec::new(),
                    cleared_at: None,
                    images: if failed {
                        vec![]
                    } else {
                        vec![image_ref("private preview")]
                    },
                }],
            ),
        ])
        .await;
        assert!(rows.contains(expected), "{rows}");
        assert!(!rows.contains("private"), "{rows}");
    }
}
