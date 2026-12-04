//! The latest payload each plugin's daemon half sent its UI half (plugins
//! A14): one per session, plugin and name, within a cap on each payload and
//! on what a session holds.
//!
//! The cache stores what `rb.emit` sent and never reads it. A client that
//! opens or attaches to a session is sent the set again, so a TUI that
//! restarts shows a plugin's panel at once.

use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Mutex;

/// The most one payload may take, as JSON.
pub const PAYLOAD_MAX_BYTES: usize = 64 * 1024;

/// The most the payloads of one session may take together.
pub const SESSION_MAX_BYTES: usize = 1024 * 1024;

/// The longest payload name.
pub const NAME_MAX_BYTES: usize = 128;

/// Why a payload was not kept. Nothing was stored or sent, and the payload
/// the plugin sent before under the same name stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The name is empty or longer than [`NAME_MAX_BYTES`].
    Name { bytes: usize },
    /// The payload alone is over [`PAYLOAD_MAX_BYTES`].
    TooLarge { name: String, bytes: usize },
    /// The session would hold more than [`SESSION_MAX_BYTES`].
    SessionFull {
        name: String,
        bytes: usize,
        held: usize,
    },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Name { bytes } => write!(
                f,
                "the payload name must be 1 to {NAME_MAX_BYTES} bytes, not {bytes}"
            ),
            Refused::TooLarge { name, bytes } => write!(
                f,
                "the payload {name:?} is {bytes} bytes, over the limit of {PAYLOAD_MAX_BYTES}"
            ),
            Refused::SessionFull { name, bytes, held } => write!(
                f,
                "the payload {name:?} is {bytes} bytes, and the session already holds {held} \
                 of its {SESSION_MAX_BYTES}"
            ),
        }
    }
}

impl std::error::Error for Refused {}

/// One kept payload.
#[derive(Clone, Debug, PartialEq)]
pub struct Payload {
    pub plugin: String,
    pub name: String,
    pub value: Value,
}

struct Entry {
    value: Value,
    bytes: usize,
    /// The count of payloads the session had kept when this one was.
    generation: u64,
}

#[derive(Default)]
struct Held {
    entries: BTreeMap<(String, String), Entry>,
    total: usize,
    /// How many payloads the session has kept. Only grows.
    generation: u64,
}

/// The payloads of every open session.
#[derive(Default)]
pub struct Payloads {
    sessions: Mutex<HashMap<String, Held>>,
}

impl Payloads {
    /// Keep `value` as the latest payload of (`session`, `plugin`, `name`),
    /// and call `stored` while the cache is still locked, so the payloads
    /// reach the clients in the order they were kept. A null value removes
    /// the payload. Nothing is kept when a cap says no.
    pub fn set(
        &self,
        session: &str,
        plugin: &str,
        name: &str,
        value: Value,
        stored: impl FnOnce(),
    ) -> Result<(), Refused> {
        if name.is_empty() || name.len() > NAME_MAX_BYTES {
            return Err(Refused::Name { bytes: name.len() });
        }
        let bytes = if value.is_null() {
            0
        } else {
            // A value is always serializable. Counting writes nothing.
            serde_json::to_vec(&value).map_or(usize::MAX, |json| json.len())
        };
        if bytes > PAYLOAD_MAX_BYTES {
            return Err(Refused::TooLarge {
                name: name.to_string(),
                bytes,
            });
        }
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let held = sessions.entry(session.to_string()).or_default();
        let key = (plugin.to_string(), name.to_string());
        let before = held.entries.get(&key).map_or(0, |entry| entry.bytes);
        let total = held.total - before + bytes;
        if total > SESSION_MAX_BYTES {
            return Err(Refused::SessionFull {
                name: name.to_string(),
                bytes,
                held: held.total - before,
            });
        }
        held.total = total;
        if value.is_null() {
            held.generation += 1;
            held.entries.remove(&key);
        } else {
            held.generation += 1;
            let generation = held.generation;
            held.entries.insert(
                key,
                Entry {
                    value,
                    bytes,
                    generation,
                },
            );
        }
        stored();
        Ok(())
    }

    /// Run `attach` while the cache is locked, and return what it returned
    /// with the mark of the cache at that moment. `attach` puts a client on
    /// the session's stream: every payload kept before it is not sent to the
    /// client and is at or below the mark, every one kept after is sent to
    /// it live and is above the mark. Keeping a payload sends it while the
    /// cache is locked, so no payload falls between the two.
    pub fn attach<R>(&self, session: &str, attach: impl FnOnce() -> R) -> (R, u64) {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let attached = attach();
        let mark = sessions.get(session).map_or(0, |held| held.generation);
        (attached, mark)
    }

    /// Call `each` with every payload `session` holds that was kept at or
    /// before `mark` (see [`Payloads::attach`]), ordered by plugin and name,
    /// while the cache is locked. A payload kept after `mark` reached the
    /// client on the stream, and a replay of an older one would only repeat
    /// it or put a stale value after it. A payload kept from now on is kept
    /// after `each` saw the last of these, so nothing arrives out of order.
    pub fn each_up_to(&self, session: &str, mark: u64, mut each: impl FnMut(Payload)) {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(held) = sessions.get(session) else {
            return;
        };
        for ((plugin, name), entry) in held.entries.iter().filter(|(_, e)| e.generation <= mark) {
            each(Payload {
                plugin: plugin.clone(),
                name: name.clone(),
                value: entry.value.clone(),
            });
        }
    }

    /// What `session` holds, ordered by plugin and name.
    pub fn snapshot(&self, session: &str) -> Vec<Payload> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.get(session).map_or_else(Vec::new, |held| {
            held.entries
                .iter()
                .map(|((plugin, name), entry)| Payload {
                    plugin: plugin.clone(),
                    name: name.clone(),
                    value: entry.value.clone(),
                })
                .collect()
        })
    }

    /// The session ended: let go of what it held.
    pub fn forget(&self, session: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(
        p: &Payloads,
        session: &str,
        plugin: &str,
        name: &str,
        value: Value,
    ) -> Result<(), Refused> {
        p.set(session, plugin, name, value, || {})
    }

    #[test]
    fn the_latest_payload_per_session_plugin_and_name_stands() {
        let p = Payloads::default();
        set(&p, "s1", "todo", "items", json!([1])).unwrap();
        set(&p, "s1", "todo", "items", json!([1, 2])).unwrap();
        set(&p, "s1", "todo", "count", json!(2)).unwrap();
        set(&p, "s1", "git", "items", json!("x")).unwrap();
        set(&p, "s2", "todo", "items", json!([9])).unwrap();
        let held = p.snapshot("s1");
        let names: Vec<_> = held
            .iter()
            .map(|p| (p.plugin.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [("git", "items"), ("todo", "count"), ("todo", "items")]
        );
        assert_eq!(held[2].value, json!([1, 2]));
        assert_eq!(p.snapshot("s2").len(), 1);
        p.forget("s1");
        assert!(p.snapshot("s1").is_empty());
        assert_eq!(p.snapshot("s2").len(), 1);
    }

    #[test]
    fn null_removes_a_payload_and_frees_its_bytes() {
        let p = Payloads::default();
        let big = json!("x".repeat(PAYLOAD_MAX_BYTES - 2));
        for n in 0..16 {
            set(&p, "s", "a", &format!("n{n}"), big.clone()).unwrap();
        }
        let full = set(&p, "s", "a", "one-more", big.clone()).unwrap_err();
        assert!(matches!(full, Refused::SessionFull { .. }), "{full:?}");
        set(&p, "s", "a", "n3", Value::Null).unwrap();
        set(&p, "s", "a", "one-more", big).unwrap();
        assert_eq!(p.snapshot("s").len(), 16);
    }

    #[test]
    fn a_payload_over_the_cap_is_refused_and_the_old_one_stands() {
        let p = Payloads::default();
        set(&p, "s", "a", "n", json!("small")).unwrap();
        let huge = json!("x".repeat(PAYLOAD_MAX_BYTES));
        let refused = set(&p, "s", "a", "n", huge).unwrap_err();
        assert!(
            matches!(refused, Refused::TooLarge { bytes, .. } if bytes == PAYLOAD_MAX_BYTES + 2)
        );
        assert!(refused.to_string().contains("over the limit of 65536"));
        assert_eq!(p.snapshot("s")[0].value, json!("small"));
    }

    #[test]
    fn replacing_a_payload_counts_its_new_size_only() {
        let p = Payloads::default();
        let big = json!("x".repeat(PAYLOAD_MAX_BYTES - 2));
        for n in 0..16 {
            set(&p, "s", "a", &format!("n{n}"), big.clone()).unwrap();
        }
        // The session is at its cap, and a payload under an existing name
        // takes the old one's place.
        set(&p, "s", "a", "n0", big).unwrap();
        let tiny = set(&p, "s", "a", "n0", json!(1));
        assert!(tiny.is_ok());
    }

    #[test]
    fn a_bad_name_is_refused_and_nothing_is_called() {
        let p = Payloads::default();
        let mut called = false;
        let long = "n".repeat(NAME_MAX_BYTES + 1);
        for name in ["", long.as_str()] {
            let refused = p
                .set("s", "a", name, json!(1), || called = true)
                .unwrap_err();
            assert!(matches!(refused, Refused::Name { .. }));
        }
        assert!(!called);
        assert!(p.snapshot("s").is_empty());
    }

    #[test]
    fn a_payload_kept_while_the_set_is_handed_out_waits_for_it() {
        use std::sync::Arc;
        let p = Arc::new(Payloads::default());
        set(&p, "s", "a", "n", json!(1)).unwrap();
        let (stored_tx, stored_rx) = std::sync::mpsc::channel();
        let mut seen = Vec::new();
        let mut writer = None;
        p.each_up_to("s", u64::MAX, |payload| {
            seen.push(payload.value);
            let p = p.clone();
            let stored_tx = stored_tx.clone();
            writer = Some(std::thread::spawn(move || {
                p.set("s", "a", "n", json!(2), || stored_tx.send(()).unwrap())
                    .unwrap();
            }));
            #[expect(
                clippy::disallowed_methods,
                reason = "ratchet: a test sleeps instead of waiting on a signal"
            )]
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(
                stored_rx.try_recv().is_err(),
                "kept while the set was handed out"
            );
        });
        writer.expect("a writer").join().unwrap();
        assert_eq!(seen, [json!(1)]);
        assert!(stored_rx.try_recv().is_ok(), "kept once the set was out");
        assert_eq!(p.snapshot("s")[0].value, json!(2));
    }

    #[test]
    fn the_stored_callback_runs_for_a_kept_payload_only() {
        let p = Payloads::default();
        let mut kept = 0;
        p.set("s", "a", "n", json!(1), || kept += 1).unwrap();
        let huge = json!("x".repeat(PAYLOAD_MAX_BYTES));
        let _ = p.set("s", "a", "n", huge, || kept += 1);
        assert_eq!(kept, 1);
    }
}
