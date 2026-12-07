//! A long session opens with its newest messages, and a client pages the
//! rest in from the real daemon until it holds the whole transcript.

use crate::harness::{Env, Script};
use rb_client::client::{DaemonClient, Incoming};
use rb_client::view::SessionView;
use rb_ipc::{ClientRequest, ServerEvent};
use rb_schema::session::SessionRecord;
use rb_schema::transcript::TranscriptMessage;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_pages_back_to_the_start_and_ends_with_the_whole_transcript() {
    let env = Env::new(Script::new()).await;
    let mut record = SessionRecord::new("fake", "fake-1", &env.work_dir.to_string_lossy());
    for n in 0..200 {
        let text = format!("message {n} {}", "lorem ipsum ".repeat(250));
        record.messages.push(if n % 2 == 0 {
            TranscriptMessage::user_text(text)
        } else {
            TranscriptMessage::assistant_text(text)
        });
    }
    let id = record.id.clone();
    env.store().save(&record).await.expect("save the session");
    let daemon = env.serve().await;

    let client = DaemonClient::connect_quiet(&env.daemon_paths().socket_path)
        .await
        .expect("connect");
    let mut view = SessionView::default();
    let opened = client
        .request(ClientRequest::OpenSession {
            resume: Some(id.clone()),
            provider: "fake".into(),
            model: "fake-1".into(),
            cwd: env.work_dir.to_string_lossy().into_owned(),
            add_dirs: Vec::new(),
            plugin_dirs: Vec::new(),
            trust_workspace: false,
            grants: Vec::new(),
            session_id: None,
            selection_override: None,
            self_dev: false,
            dangerous: false,
            unlock: false,
        })
        .await
        .expect("resume the session");
    for event in opened {
        view.apply(Incoming::Server(event)).expect("reduce");
    }
    let whole = env.store().peek(&id).await.expect("read the log").messages;
    assert_eq!(whole.len(), 200);
    let earlier = view.transcript.earlier;
    assert!(earlier > 0, "the open sent the whole transcript");
    assert_eq!(view.transcript.messages[..], whole[earlier..]);

    let mut pages = 0;
    while view.transcript.earlier > 0 {
        let before = view.transcript.messages[0].id.clone();
        let page = client
            .request(ClientRequest::LoadTranscript {
                session_id: id.clone(),
                before,
                max_bytes: Some(64 * 1024),
            })
            .await
            .expect("a page");
        assert!(
            matches!(
                page[..],
                [ServerEvent::TranscriptPage { missing: false, .. }]
            ),
            "{page:?}"
        );
        for event in page {
            view.apply(Incoming::Server(event)).expect("reduce");
        }
        pages += 1;
        assert!(pages <= 200, "the pages never reached the start");
    }
    assert!(pages > 1, "{pages} pages");
    assert_eq!(view.transcript.messages, whole);
    drop(client);
    env.stop(daemon).await;
}
