use super::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    n: u32,
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_section_round_trips_and_the_file_is_private() {
    let dir = tempfile::tempdir().unwrap();
    let file = JsonFile::at(dir.path().join("data/state.json"), "state");
    file.change_at(
        &["projects", "/w/app", "rules"],
        |rules: &mut Vec<String>| {
            rules.push("allow ls".into());
        },
    )
    .unwrap();
    let rules: Vec<String> = file.read_at(&["projects", "/w/app", "rules"]);
    assert_eq!(rules, ["allow ls"]);
    assert_eq!(mode(file.path()), 0o600);
    assert_eq!(mode(&dir.path().join("data/state.json.lock")), 0o600);
}

#[test]
fn a_section_nobody_asked_about_passes_through() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(&path, r#"{"future":{"keep":1},"trust":{"a":1}}"#).unwrap();
    let file = JsonFile::at(&path, "state");
    file.change_at(&["trust"], |trust: &mut BTreeMap<String, u32>| {
        trust.insert("b".into(), 2);
    })
    .unwrap();
    let all: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(all["future"]["keep"], 1);
    assert_eq!(all["trust"]["a"], 1);
    assert_eq!(all["trust"]["b"], 2);
}

#[test]
fn an_option_set_to_none_removes_the_section() {
    let dir = tempfile::tempdir().unwrap();
    let file = JsonFile::at(dir.path().join("c.json"), "credentials");
    file.change_at(&["providers", "zai"], |slot: &mut Option<Entry>| {
        *slot = Some(Entry { n: 1 });
    })
    .unwrap();
    assert_eq!(
        file.read_at::<Option<Entry>>(&["providers", "zai"]),
        Some(Entry { n: 1 })
    );
    file.change_at(&["providers", "zai"], |slot: &mut Option<Entry>| {
        *slot = None;
    })
    .unwrap();
    assert_eq!(file.read_at::<Option<Entry>>(&["providers", "zai"]), None);
}

#[test]
fn many_writers_on_one_file_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let writers: Vec<_> = (0..8u32)
        .map(|w| {
            let path = path.clone();
            std::thread::spawn(move || {
                // A handle of its own each, as another process would have.
                let file = JsonFile::at(path, "state");
                for i in 0..20u32 {
                    let section = if i % 2 == 0 { "trust" } else { "grants" };
                    file.change_at(&[section], |map: &mut BTreeMap<String, u32>| {
                        map.insert(format!("{w}-{i}"), i);
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let file = JsonFile::at(&path, "state");
    let trust: BTreeMap<String, u32> = file.read_at(&["trust"]);
    let grants: BTreeMap<String, u32> = file.read_at(&["grants"]);
    assert_eq!(trust.len() + grants.len(), 160);
}

#[test]
fn a_file_that_does_not_parse_holds_nothing_and_is_kept_aside() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secrets.json");
    std::fs::write(&path, "{ not json").unwrap();
    let file = JsonFile::at(&path, "credentials");
    assert_eq!(
        file.read_at::<BTreeMap<String, u32>>(&["providers"]),
        BTreeMap::new()
    );
    file.change_at(&["providers"], |map: &mut BTreeMap<String, u32>| {
        map.insert("a".into(), 1);
    })
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("secrets.json.bad")).unwrap(),
        "{ not json"
    );
    assert_eq!(mode(&dir.path().join("secrets.json.bad")), 0o600);
    assert_eq!(
        file.read_at::<BTreeMap<String, u32>>(&["providers"])["a"],
        1
    );
}

#[test]
fn no_temporary_file_is_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let file = JsonFile::at(dir.path().join("state.json"), "state");
    file.change_at(&["a"], |n: &mut u32| *n += 1).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["state.json", "state.json.lock"]);
}

#[test]
fn a_second_holder_of_the_lock_waits_for_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json.lock");
    let first = FileLock::take(&path).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let waiter = {
        let path = path.clone();
        std::thread::spawn(move || {
            let _second = FileLock::take(&path).unwrap();
            tx.send(()).unwrap();
        })
    };
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(200))
            .is_err(),
        "the lock is held"
    );
    drop(first);
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .expect("the lock was released");
    waiter.join().unwrap();
}

#[test]
fn is_sound_tells_a_file_that_would_be_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let file = JsonFile::at(dir.path().join("state.json"), "state");
    assert!(file.is_sound(), "missing is sound");
    std::fs::write(file.path(), "{}").unwrap();
    assert!(file.is_sound());
    std::fs::write(file.path(), "[1]").unwrap();
    assert!(!file.is_sound());
    std::fs::write(file.path(), "{ nope").unwrap();
    assert!(!file.is_sound());
    assert!(
        !dir.path().join("state.json.bad").exists(),
        "reading sets nothing aside"
    );
}

#[test]
fn a_record_that_does_not_read_survives_a_write_of_its_neighbours() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(&path, r#"{"trust":{"good":{"n":1},"bad":"not an entry"}}"#).unwrap();
    let file = JsonFile::at(&path, "state");
    let all: BTreeMap<String, Value> = file.read_at(&["trust"]);
    let entries: BTreeMap<String, Entry> = decode_records(all, "trust");
    assert_eq!(entries.len(), 1);
    file.change_at(&["trust"], |all: &mut BTreeMap<String, Value>| {
        all.insert("new".into(), serde_json::json!({"n": 2}));
    })
    .unwrap();
    let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(after["trust"]["bad"], "not an entry");
    assert_eq!(after["trust"]["new"]["n"], 2);
}

#[test]
fn a_file_that_cannot_be_read_is_never_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secrets.json");
    // A link to itself cannot be read (ELOOP) for any user, root included,
    // and a rename over it would succeed, so a write that ignored the read
    // error would replace it.
    std::os::unix::fs::symlink(&path, &path).unwrap();
    let file = JsonFile::at(&path, "secrets");
    assert!(!file.is_sound());
    let result = file.change_at(&["providers", "b"], |slot: &mut Option<u32>| {
        *slot = Some(1)
    });
    assert!(result.is_err(), "the write is refused");
    assert!(
        !dir.path().join("secrets.json.bad").exists(),
        "nothing set aside"
    );
    assert_eq!(
        std::fs::read_link(&path).unwrap(),
        path,
        "the file is untouched"
    );
}

#[test]
fn a_sound_change_leaves_a_file_that_does_not_parse_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.json");
    let typo = r#"{ "opt": { "themes": { "default": "nord" }, } }"#;
    std::fs::write(&path, typo).unwrap();
    let file = JsonFile::at(&path, "settings");
    let error = file
        .change_sound_at(&["model"], |slot: &mut Option<Entry>| {
            *slot = Some(Entry { n: 1 })
        })
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("settings.json"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        typo,
        "nothing written"
    );
    assert!(!dir.path().join("settings.json.bad").exists());
    // A missing file and a sound one take the change.
    std::fs::remove_file(&path).unwrap();
    file.change_sound_at(&["model"], |slot: &mut Option<Entry>| {
        *slot = Some(Entry { n: 2 })
    })
    .unwrap();
    assert_eq!(
        file.read_at::<Option<Entry>>(&["model"]),
        Some(Entry { n: 2 })
    );
}
