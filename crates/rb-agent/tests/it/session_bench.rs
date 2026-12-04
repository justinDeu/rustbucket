//! Timing probe for session persistence. Not part of the gate. Run with
//! `bbcargo test -p rb-agent --test it session_bench -- --ignored --nocapture`, adding
//! `--release` for numbers that mean something.
use rb_agent::session::store::SessionStore;
use rb_schema::session::SessionRecord;
use rb_schema::transcript::TranscriptMessage;
use std::path::Path;
use std::time::Instant;

/// What `SessionStore::save` did before the append-only log: serialize the
/// whole record, write it to a temp file, fsync, rename.
async fn legacy_save(dir: &Path, session: &SessionRecord) {
    use tokio::io::AsyncWriteExt;
    tokio::fs::create_dir_all(dir).await.unwrap();
    let path = dir.join(format!("{}.json", session.id));
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string(session).unwrap();
    let mut file = tokio::fs::File::create(&tmp).await.unwrap();
    file.write_all(json.as_bytes()).await.unwrap();
    file.sync_all().await.unwrap();
    drop(file);
    tokio::fs::rename(&tmp, &path).await.unwrap();
}

/// What `list_sessions` did: open and parse every session file.
async fn legacy_list(dir: &Path) -> usize {
    let mut entries = tokio::fs::read_dir(dir).await.unwrap();
    let mut n = 0;
    while let Some(entry) = entries.next_entry().await.unwrap() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json = tokio::fs::read_to_string(&path).await.unwrap();
        let _: SessionRecord = serde_json::from_str(&json).unwrap();
        n += 1;
    }
    n
}

/// A directory on the disk the target dir lives on, not on tmpfs, where
/// fsync costs nothing.
fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn body(i: usize) -> String {
    format!("message {i} ").repeat(120)
}

fn session_with(n: usize) -> SessionRecord {
    let mut s = SessionRecord::new("p", "m", "/work/proj");
    for i in 0..n {
        let m = if i % 2 == 0 {
            TranscriptMessage::user_text(body(i))
        } else {
            TranscriptMessage::assistant_text(body(i))
        };
        s.messages.push(m);
    }
    s
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

#[tokio::test]
#[ignore]
async fn bench_sessions() {
    let dir = scratch();
    let store = SessionStore::new(dir.path().join("sessions"));
    let old_dir = dir.path().join("old");

    println!("save of one new message, median of 40");
    for n in [50usize, 500, 2000] {
        let mut s = session_with(n);
        store.save(&s).await.unwrap();
        legacy_save(&old_dir, &s).await;
        let (mut new, mut old) = (Vec::new(), Vec::new());
        for i in 0..40 {
            s.messages
                .push(TranscriptMessage::assistant_text(body(n + i)));
            s.touch();
            let t = Instant::now();
            legacy_save(&old_dir, &s).await;
            old.push(ms(t));
            let t = Instant::now();
            store.save(&s).await.unwrap();
            new.push(ms(t));
        }
        println!(
            "  {n:>5} msgs: before {:>8.3} ms   after {:>7.3} ms",
            median(old),
            median(new)
        );
    }

    let list_dir = scratch();
    let sessions = list_dir.path().join("sessions");
    let old_sessions = list_dir.path().join("old");
    let store = SessionStore::new(sessions.clone());
    for _ in 0..300 {
        let s = session_with(100);
        store.save(&s).await.unwrap();
        legacy_save(&old_sessions, &s).await;
    }
    println!("list of 300 sessions with 100 messages each");
    let t = Instant::now();
    let n = legacy_list(&old_sessions).await;
    println!(
        "  before (parse every file):        {n} in {:>8.2} ms",
        ms(t)
    );
    let t = Instant::now();
    let n = store.list().await.unwrap().len();
    println!(
        "  after, first list, builds index:  {n} in {:>8.2} ms",
        ms(t)
    );
    let t = Instant::now();
    let n = store.list().await.unwrap().len();
    println!(
        "  after, same process:              {n} in {:>8.2} ms",
        ms(t)
    );
    let t = Instant::now();
    let n = SessionStore::new(sessions.clone())
        .list()
        .await
        .unwrap()
        .len();
    println!(
        "  after, new process, index file:   {n} in {:>8.2} ms",
        ms(t)
    );
    std::fs::remove_file(sessions.join(".index.json")).unwrap();
    let t = Instant::now();
    let n = SessionStore::new(sessions).list().await.unwrap().len();
    println!(
        "  after, no index file (rebuild):   {n} in {:>8.2} ms",
        ms(t)
    );
}
