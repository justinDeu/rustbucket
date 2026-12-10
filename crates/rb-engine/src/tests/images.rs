//! Images in the engine: what a client uploads, what a turn sends the model,
//! and what a fork takes with it.

use super::*;
use crate::testing::{FnProvider, TestSession, test_session, text};
use base64::Engine as _;
use rb_ipc::{ImageInput, ImagePayload};

/// A small PNG: 8 x 4 pixels, valid, so ingest can read its size.
fn png() -> Vec<u8> {
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(image::RgbImage::new(8, 4))
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

fn payload(name: &str, bytes: &[u8]) -> ImageInput {
    ImageInput::Upload(ImagePayload {
        name: name.to_string(),
        media_type: "image/png".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

async fn session() -> (
    TestSession,
    Arc<std::sync::Mutex<Vec<rb_providers::ProviderRequest>>>,
) {
    let (provider, requests) = FnProvider::new(|n, _| text(&format!("reply {n}")));
    let s = test_session(fake_config(), provider, "regular", "").await;
    (s, requests)
}

async fn blob_dir(s: &TestSession, id: &str) -> std::path::PathBuf {
    let record = s.app.store.peek(id).await.expect("session");
    s.app.store.blob_dir_of(&record)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_stored_in_the_sessions_blob_directory_and_named_by_its_hash() {
    let (s, _) = session().await;
    let data = png();
    let blocks = s
        .app
        .image_blocks(
            &s.id,
            vec![payload("Image #1", &data), payload("Image #2", &data)],
        )
        .await
        .unwrap();
    let [ContentBlock::Image(first), ContentBlock::Image(second)] = &blocks[..] else {
        panic!("{blocks:?}");
    };
    assert_eq!((first.width, first.height), (8, 4));
    assert_eq!(first.name.as_deref(), Some("Image #1"));
    assert_eq!(second.name.as_deref(), Some("Image #2"));
    assert_eq!(first.hash, second.hash, "the same bytes are one blob");

    let record = s.handle.lock().await.clone();
    let dir = s.app.store.blob_dir_of(&record);
    assert_eq!(std::fs::read(dir.join(&first.hash)).unwrap(), data);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_is_not_a_picture_is_refused_and_names_the_file() {
    let (s, _) = session().await;
    let err = s
        .app
        .image_blocks(&s.id, vec![payload("notes.txt", b"words, not pixels")])
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("notes.txt"), "{err:#}");
    assert!(format!("{err:#}").contains("not a PNG, JPEG, GIF or WebP"));

    let bad = ImageInput::Upload(ImagePayload {
        name: "Image #1".into(),
        media_type: "image/png".into(),
        data: "!!! not base64 !!!".into(),
    });
    let err = s.app.image_blocks(&s.id, vec![bad]).await.unwrap_err();
    assert!(format!("{err:#}").contains("not valid base64"), "{err:#}");

    // Nothing was stored for either.
    let record = s.handle.lock().await.clone();
    assert!(!s.app.store.blob_dir_of(&record).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_sends_the_model_the_bytes_of_its_pictures() {
    let (s, requests) = session().await;
    let data = png();
    let mut blocks = s
        .app
        .image_blocks(&s.id, vec![payload("Image #1", &data)])
        .await
        .unwrap();
    blocks.push(ContentBlock::Text {
        text: "look at [Image #1]".into(),
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .send_message(&s.id, blocks, tx, CancellationToken::new())
        .await
        .unwrap();

    let requests = requests.lock().unwrap();
    let request = &requests[0];
    let hashes: Vec<&String> = request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|b| match b {
            ContentBlock::Image(image) => Some(&image.hash),
            _ => None,
        })
        .collect();
    assert_eq!(hashes.len(), 1);
    assert_eq!(request.images.get(hashes[0]), Some(&data[..]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fork_takes_the_pictures_of_its_parent_with_it() {
    let (s, _) = session().await;
    let data = png();
    let mut blocks = s
        .app
        .image_blocks(&s.id, vec![payload("Image #1", &data)])
        .await
        .unwrap();
    blocks.push(ContentBlock::Text {
        text: "look at [Image #1]".into(),
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .send_message(&s.id, blocks, tx, CancellationToken::new())
        .await
        .unwrap();
    s.send("and another thing", CancellationToken::new()).await;

    let events = s.app.fork_session(&s.id, None, None).await.unwrap();
    let [ServerEvent::SessionForked { session_id, .. }] = &events[..] else {
        panic!("{events:?}");
    };
    let hash = rb_agent::session::blobs::BlobStore::hash_of(&data);
    let parent = blob_dir(&s, &s.id).await;
    let fork = blob_dir(&s, session_id).await;
    assert_ne!(parent, fork);
    assert_eq!(std::fs::read(fork.join(&hash)).unwrap(), data);
    assert!(parent.join(&hash).is_file(), "the parent keeps its own");
}

/// Send `text` with the picture `data` under the chip `[Image #1]`, as a
/// client's `SendMessage` does.
async fn send_with_picture(s: &TestSession, data: &[u8], text: &str) {
    let mut blocks = s
        .app
        .image_blocks(&s.id, vec![payload("Image #1", data)])
        .await
        .unwrap();
    blocks.push(ContentBlock::Text {
        text: text.to_string(),
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .send_message(&s.id, blocks, tx, CancellationToken::new())
        .await
        .unwrap();
}

/// The turns the session lists, with their pictures.
async fn listed_turns(s: &TestSession) -> Vec<rb_ipc::TurnInfo> {
    let events = s.app.list_turns(&s.id).await.unwrap();
    let [ServerEvent::TurnList { turns, .. }] = &events[..] else {
        panic!("{events:?}");
    };
    turns.clone()
}

/// Regression: a rewound prompt came back with its `[Image #1]` chip and
/// without the picture, so sending it again dropped the image.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewound_turn_lists_its_pictures_and_they_can_be_sent_again() {
    let (s, requests) = session().await;
    let data = png();
    send_with_picture(&s, &data, "[Image #1] why is this button misaligned?").await;

    let turns = listed_turns(&s).await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].images.len(), 1);
    assert_eq!(turns[0].images[0].name.as_deref(), Some("Image #1"));
    let picture = turns[0].images[0].clone();

    // The rewind cuts the messages. The blob stays in the session.
    let revision = match &s.app.list_turns(&s.id).await.unwrap()[..] {
        [ServerEvent::TurnList { revision, .. }] => *revision,
        other => panic!("{other:?}"),
    };
    let events = s
        .app
        .clone()
        .rewind_session(
            &s.id,
            &turns[0].message_id,
            revision,
            rb_ipc::SnapshotRestore::Conversation,
        )
        .await
        .unwrap();
    assert!(events.is_empty(), "the bus carries the result: {events:?}");
    let record = s.app.store.peek(&s.id).await.unwrap();
    assert!(record.messages.is_empty());
    let dir = s.app.store.blob_dir_of(&record);
    assert!(dir.join(&picture.hash).is_file());

    // Sent again by reference, the model gets the same bytes.
    let mut blocks = s
        .app
        .image_blocks(&s.id, vec![ImageInput::Stored(picture.clone())])
        .await
        .unwrap();
    let [ContentBlock::Image(again)] = &blocks[..] else {
        panic!("{blocks:?}");
    };
    assert_eq!(again.hash, picture.hash);
    blocks.push(ContentBlock::Text {
        text: "[Image #1] why is this button misaligned? (reworded)".into(),
    });
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    s.app
        .clone()
        .send_message(&s.id, blocks, tx, CancellationToken::new())
        .await
        .unwrap();
    let requests = requests.lock().unwrap();
    let last = requests.last().unwrap();
    assert_eq!(last.images.get(&picture.hash), Some(&data[..]));
}

/// A client names a picture by reference, so the daemon takes only what the
/// session holds, described by the stored bytes and not by the claim.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_reference_is_checked_against_the_sessions_blobs() {
    let (s, _) = session().await;
    let data = png();
    send_with_picture(&s, &data, "[Image #1] look").await;
    let mut picture = listed_turns(&s).await[0].images[0].clone();

    // The claim's size and kind are not believed.
    picture.media_type = "image/jpeg".into();
    picture.width = 4000;
    let blocks = s
        .app
        .image_blocks(&s.id, vec![ImageInput::Stored(picture.clone())])
        .await
        .unwrap();
    let [ContentBlock::Image(taken)] = &blocks[..] else {
        panic!("{blocks:?}");
    };
    assert_eq!(taken.media_type, "image/png");
    assert_eq!((taken.width, taken.height), (8, 4));

    // A hash the session does not hold, or one that leaves its directory.
    let mut missing = picture.clone();
    missing.hash = "d".repeat(64);
    let err = s
        .app
        .image_blocks(&s.id, vec![ImageInput::Stored(missing)])
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("not stored in this session"),
        "{err:#}"
    );
    let mut escape = picture;
    escape.hash = "../../../etc/passwd".into();
    assert!(
        s.app
            .image_blocks(&s.id, vec![ImageInput::Stored(escape)])
            .await
            .is_err()
    );
}

/// A fork cut before a turn brings that turn's pictures too: the prompt goes
/// back in the input box, and the picture goes with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_before_a_turn_keeps_that_turns_pictures() {
    let (s, _) = session().await;
    let data = png();
    s.send("first", CancellationToken::new()).await;
    send_with_picture(&s, &data, "[Image #1] second").await;
    let turns = listed_turns(&s).await;
    assert_eq!(turns.len(), 2);
    let picture = turns[1].images[0].clone();

    let events = s
        .app
        .fork_session(&s.id, Some(&turns[1].message_id), None)
        .await
        .unwrap();
    let [ServerEvent::SessionForked { session_id, .. }] = &events[..] else {
        panic!("{events:?}");
    };
    let fork = blob_dir(&s, session_id).await;
    assert_eq!(std::fs::read(fork.join(&picture.hash)).unwrap(), data);
}

/// A message waiting in the daemon's queue lists its pictures, so a client
/// that takes it back can put them under their chips.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_carries_its_pictures_and_lists_them() {
    use rb_ipc::Delivery;
    let (s, _) = session().await;
    let data = png();
    // A turn holds the session, so the message waits.
    s.app
        .hold_turn_for_test(&s.id.clone(), CancellationToken::new());
    let event = s
        .app
        .submit_input(
            &s.id,
            "tui",
            crate::turns::Submission {
                content: "[Image #1] after this".into(),
                mentions: Vec::new(),
                images: vec![payload("Image #1", &data)],
                delivery: Delivery::Queue,
                client_msg_id: "q1".into(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(event, ServerEvent::InputAdmitted { .. }));

    let waiting = s.app.queued_inputs(&s.id);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].images.len(), 1);
    assert_eq!(waiting[0].images[0].name.as_deref(), Some("Image #1"));
    assert_eq!(waiting[0].text, "[Image #1] after this");
    s.app.interrupt_for_queue(&s.id, None).await.unwrap();
    let after_escape = s.app.queued_inputs(&s.id);
    assert_eq!(
        after_escape, waiting,
        "Esc must not drop images or pull input back"
    );
    assert!(
        s.app
            .turn_token_for_test(&s.id)
            .expect("a held slot")
            .is_cancelled()
    );
    s.app.free_turn_for_test(&s.id);
}
