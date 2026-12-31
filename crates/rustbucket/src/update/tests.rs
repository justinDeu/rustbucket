//! The updater against a release directory served over HTTP: the signed
//! fixture `scripts/update-fixtures.py` wrote.

use super::*;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Serve `root` over HTTP on 127.0.0.1 until the handle drops: GET only, a
/// file or 404.
struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(root: PathBuf) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task =
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let root = root.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..n]);
                    }
                    let text = String::from_utf8_lossy(&request);
                    let path = text
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .trim_start_matches('/')
                        .to_string();
                    let file = root.join(&path);
                    let response = match (path.contains(".."), std::fs::read(&file)) {
                    (false, Ok(body)) => {
                        let mut head = format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        head.extend_from_slice(&body);
                        head
                    }
                    _ => b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_vec(),
                };
                    let _ = stream.write_all(&response).await;
                });
            }
        });
    Server { base, task }
}

fn resolved(base: &str) -> source::Resolved {
    source::Inputs {
        flag_source: Some(base.into()),
        env_keys: Some(release::testdata::key()),
        build_channel: "main".into(),
        ..source::Inputs::default()
    }
    .resolve()
    .unwrap()
}

const TRIPLE: &str = "x86_64-unknown-linux-gnu";

#[tokio::test]
async fn a_release_is_fetched_verified_staged_and_installed() {
    let server = serve(release::testdata::root()).await;
    let resolved = resolved(&server.base);
    let fetcher = Fetcher::new().unwrap();
    let manifest = fetcher.manifest(&resolved, None).await.unwrap();
    assert_eq!(manifest.sequence, 2);
    let data = rb_testing::TestDir::new();
    let staged = install::stage(&fetcher, &resolved, manifest, &data, TRIPLE)
        .await
        .unwrap();
    assert!(staged.binary.starts_with(data.join("updates/2")));
    // A second stage of the same sequence reuses the download.
    let again = fetcher.manifest(&resolved, Some(2)).await.unwrap();
    install::stage(&fetcher, &resolved, again, &data, TRIPLE)
        .await
        .unwrap();
    let bin = data.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let binary = bin.join("rustbucket");
    std::fs::write(&binary, b"the build before").unwrap();
    install::install(&staged.binary, &binary).unwrap();
    install::smoke(&binary, "0.1.0-main.2+abcdef12").unwrap();
    assert_eq!(
        std::fs::read(install::prev_of(&binary)).unwrap(),
        b"the build before"
    );
    // Installing the same build again keeps the build before as `.prev`.
    install::install(&staged.binary, &binary).unwrap();
    assert_eq!(
        std::fs::read(install::prev_of(&binary)).unwrap(),
        b"the build before"
    );
}

#[tokio::test]
async fn a_build_is_pinned_by_sequence_or_by_commit() {
    let server = serve(release::testdata::root()).await;
    let resolved = resolved(&server.base);
    let fetcher = Fetcher::new().unwrap();
    assert_eq!(pinned(&fetcher, &resolved, "2").await.unwrap().sequence, 2);
    assert_eq!(
        pinned(&fetcher, &resolved, "abcdef12")
            .await
            .unwrap()
            .sequence,
        2
    );
    let unknown = pinned(&fetcher, &resolved, "0123abcd").await.unwrap_err();
    assert!(unknown.to_string().contains("keeps no build"), "{unknown}");
    assert!(pinned(&fetcher, &resolved, "7").await.is_err());
}

#[tokio::test]
async fn a_manifest_without_a_trusted_key_is_refused() {
    let server = serve(release::testdata::root()).await;
    let mut resolved = resolved(&server.base);
    resolved.extra_keys.clear();
    let fetcher = Fetcher::new().unwrap();
    // This test binary trusts no compiled-in key.
    assert!(fetcher.manifest(&resolved, None).await.is_err());
}

#[tokio::test]
async fn a_tampered_artifact_is_refused_before_it_is_unpacked() {
    let dir = rb_testing::TestDir::new();
    let copy = dir.join("release");
    let from = release::testdata::root();
    std::fs::create_dir_all(copy.join("main/2")).unwrap();
    for file in ["main/manifest.json", "main/manifest.json.sig"] {
        std::fs::copy(from.join(file), copy.join(file)).unwrap();
    }
    let archive = format!("main/2/rustbucket-{TRIPLE}.tar.zst");
    let mut bytes = std::fs::read(from.join(&archive)).unwrap();
    bytes[20] ^= 1;
    std::fs::write(copy.join(&archive), bytes).unwrap();
    let server = serve(copy).await;
    let resolved = resolved(&server.base);
    let fetcher = Fetcher::new().unwrap();
    let manifest = fetcher.manifest(&resolved, None).await.unwrap();
    let data = rb_testing::TestDir::new();
    let error = install::stage(&fetcher, &resolved, manifest, &data, TRIPLE)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("sha256"), "{error:#}");
    assert!(!data.join("updates/2/rustbucket").exists());
}

#[tokio::test]
async fn an_unreachable_source_is_an_error_not_a_hang() {
    // A port nothing listens on: bind one, then let it go.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let resolved = resolved(&format!("http://127.0.0.1:{port}"));
    let fetcher = Fetcher::new().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(20), fetcher.manifest(&resolved, None))
        .await
        .expect("an answer in time")
        .unwrap_err();
    assert!(error.to_string().contains("cannot reach"), "{error}");
}

// A cancelled swap says "pending" only when the daemon will take the update
// at an idle window: for the binary the installer record names. For any
// other the report is the truth, unchanged, with a word on how to move it.
#[test]
fn a_cancel_is_pending_only_for_the_recorded_binary() {
    let data = rb_testing::TestDir::new();
    let binary = data.join("rustbucket");
    std::fs::write(&binary, b"a build").unwrap();
    let update = SwapKind::Update {
        install: binary.clone(),
        sequence: Some(7),
    };
    let rollback = SwapKind::Rollback {
        install: binary.clone(),
    };
    for kind in [&update, &rollback] {
        let (daemon, note) = after_cancel(&data, kind);
        assert_eq!(daemon, "unchanged");
        let note = note.unwrap();
        assert!(note.contains("Run `rustbucket update` again"), "{note}");
    }
    source::Record {
        source: "https://example.org".into(),
        channel: "main".into(),
        install: Some(binary.clone()),
    }
    .write(&data)
    .unwrap();
    for kind in [&update, &rollback] {
        assert_eq!(after_cancel(&data, kind), ("pending", None));
    }
    // A record that names another binary does not count.
    let other = data.join("other");
    std::fs::write(&other, b"another build").unwrap();
    let elsewhere = SwapKind::Update {
        install: other,
        sequence: Some(7),
    };
    assert_eq!(after_cancel(&data, &elsewhere).0, "unchanged");
}

#[test]
fn restart_wait_identifies_the_owner_and_agent() {
    let wait = WaitItem {
        kind: rb_ipc::swap::WaitKind::Child,
        session: "parent-42".into(),
        title: "scout\nreview\u{1b}".into(),
        since: 0,
        pid: Some(15),
        id: Some("agent-1".into()),
    };
    let line = describe_wait(&wait, "waiting");
    let before = [wait.clone()];
    let mut other = wait.clone();
    other.id = Some("agent-2".into());
    let rows = wait_table(Some(&before), &[other], 12_000, Some(3), 10);
    assert!(rows[0].contains("12s · 1 waiting · 1 new · 1 cleared"));
    assert!(rows[1].contains("every 3s"));
    assert!(rows[3].starts_with("new"));
    assert_eq!(fitted("台中台中", 5), "台中…");
    for label in ["scout review", "parent-42", "agent-1", "pid 15"] {
        assert!(line.contains(label), "{line:?}");
    }
    assert!(!line.contains(char::is_control));
}
