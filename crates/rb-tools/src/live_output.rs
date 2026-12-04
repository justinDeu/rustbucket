//! Live output of a running tool call, coalesced for clients.
//!
//! A shell command can write megabytes a second. Sending each read as an
//! event would flood the socket and the client's render loop. [`LiveOutput`]
//! sits between the reader and the event sink: bytes go into a small buffer
//! and a flusher task hands them to the sink at most once per
//! [`FLUSH_INTERVAL`], at most [`MAX_DELTA_BYTES`] at a time. The first bytes
//! after a quiet spell go out at once, so a command that prints one line and
//! then sleeps shows that line without delay.
//!
//! The feed is a live tail, not a log. When output arrives faster than the
//! interval allows, the oldest bytes are dropped and counted, and the client
//! sees the newest ones. The buffer never holds more than twice
//! [`MAX_DELTA_BYTES`], whatever the command does.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Shortest time between two deltas of one call.
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(80);

/// Largest delta, and half the buffer bound.
pub const MAX_DELTA_BYTES: usize = 8 * 1024;

/// One slice of live output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveDelta {
    pub text: String,
    /// Bytes dropped since the previous delta because output outran the feed.
    pub skipped_bytes: u64,
}

/// Where deltas go. The tool runner builds one per call that sends
/// `ServerEvent::ToolOutputDelta` for the call's id.
pub type DeltaSink = Arc<dyn Fn(LiveDelta) + Send + Sync>;

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    skipped: u64,
}

impl Pending {
    /// Keep the newest `max` bytes, counting what goes. Never starts the kept
    /// part inside a UTF-8 sequence.
    fn trim_to(&mut self, max: usize) {
        if self.bytes.len() <= max {
            return;
        }
        let mut cut = self.bytes.len() - max;
        while cut < self.bytes.len() && (self.bytes[cut] & 0b1100_0000) == 0b1000_0000 {
            cut += 1;
        }
        self.skipped += cut as u64;
        self.bytes.drain(..cut);
    }

    /// The text to send now, or `None` when there is nothing complete yet.
    /// A UTF-8 sequence cut by the end of the buffer waits for its rest.
    fn take(&mut self) -> Option<LiveDelta> {
        self.trim_to(MAX_DELTA_BYTES);
        let complete = match std::str::from_utf8(&self.bytes) {
            Ok(_) => self.bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            // Invalid bytes in the middle: send them lossily.
            Err(_) => self.bytes.len(),
        };
        if complete == 0 {
            return None;
        }
        let rest = self.bytes.split_off(complete);
        let sent = std::mem::replace(&mut self.bytes, rest);
        Some(LiveDelta {
            text: String::from_utf8_lossy(&sent).into_owned(),
            skipped_bytes: std::mem::take(&mut self.skipped),
        })
    }
}

struct Shared {
    pending: Mutex<Pending>,
    wake: Notify,
    /// The flusher sent a delta and is waiting out [`FLUSH_INTERVAL`].
    cooling: AtomicBool,
}

/// Coalescing front for a [`DeltaSink`]. Dropping it stops the flusher, so no
/// delta is sent after the call that owns it has returned. Bytes that were
/// waiting out the interval die with it. Bytes the idle flusher had not yet
/// got to go out first: the last line of a command is the one a reader wants,
/// and a command that ends the moment it prints must not lose it to task
/// scheduling.
pub struct LiveOutput {
    shared: Arc<Shared>,
    sink: DeltaSink,
    task: JoinHandle<()>,
}

impl LiveOutput {
    /// Start the flusher. Must run inside a tokio runtime.
    pub fn start(sink: DeltaSink) -> Self {
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending::default()),
            wake: Notify::new(),
            cooling: AtomicBool::new(false),
        });
        let flusher = shared.clone();
        let flush_sink = sink.clone();
        let task = tokio::spawn(async move {
            loop {
                flusher.wake.notified().await;
                loop {
                    // The sink runs under the lock, so the flush in `drop`
                    // cannot pass a delta that is on its way.
                    let sent = {
                        let mut pending = flusher.pending.lock().unwrap_or_else(|e| e.into_inner());
                        pending.take().map(|delta| flush_sink(delta)).is_some()
                    };
                    if !sent {
                        break;
                    }
                    flusher.cooling.store(true, Ordering::Relaxed);
                    tokio::time::sleep(FLUSH_INTERVAL).await;
                    flusher.cooling.store(false, Ordering::Relaxed);
                }
            }
        });
        Self { shared, sink, task }
    }

    /// Queue bytes the command wrote. Cheap and never blocks.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        {
            let mut pending = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.bytes.extend_from_slice(bytes);
            pending.trim_to(2 * MAX_DELTA_BYTES);
        }
        self.shared.wake.notify_one();
    }
}

impl Drop for LiveOutput {
    fn drop(&mut self) {
        self.task.abort();
        if self.shared.cooling.load(Ordering::Relaxed) {
            return;
        }
        let mut pending = self
            .shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(delta) = pending.take() {
            (self.sink)(delta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collecting_sink() -> (DeltaSink, Arc<Mutex<Vec<LiveDelta>>>) {
        let seen: Arc<Mutex<Vec<LiveDelta>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_seen = seen.clone();
        let sink: DeltaSink = Arc::new(move |delta| sink_seen.lock().unwrap().push(delta));
        (sink, seen)
    }

    #[tokio::test(start_paused = true)]
    async fn first_bytes_go_out_without_waiting_for_the_interval() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        live.push(b"hello\n");
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let deltas = seen.lock().unwrap().clone();
        assert_eq!(
            deltas,
            vec![LiveDelta {
                text: "hello\n".into(),
                skipped_bytes: 0
            }]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn many_small_pushes_coalesce_into_few_deltas() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        for i in 0..1000 {
            live.push(format!("line {i}\n").as_bytes());
            // 1000 lines over one virtual second: 1 ms apart.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(FLUSH_INTERVAL * 3).await;
        let deltas = seen.lock().unwrap().clone();
        // One virtual second at one delta per 80 ms is about 13 deltas.
        assert!(
            deltas.len() <= 20,
            "{} deltas for 1000 pushes is not coalesced",
            deltas.len()
        );
        assert!(deltas.len() >= 2, "output should arrive in several slices");
        let text: String = deltas.iter().map(|d| d.text.as_str()).collect();
        let expected: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        assert_eq!(text, expected, "nothing lost or reordered below the cap");
        assert!(deltas.iter().all(|d| d.skipped_bytes == 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_flood_keeps_the_newest_bytes_and_counts_the_rest() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        // 1 MiB with no await in between: far above what one interval can send.
        let block = vec![b'a'; 1024];
        for _ in 0..1024 {
            live.push(&block);
        }
        live.push(b"END");
        tokio::time::sleep(FLUSH_INTERVAL * 5).await;
        let deltas = seen.lock().unwrap().clone();
        assert!(deltas.iter().all(|d| d.text.len() <= MAX_DELTA_BYTES));
        let sent: usize = deltas.iter().map(|d| d.text.len()).sum();
        let skipped: u64 = deltas.iter().map(|d| d.skipped_bytes).sum();
        assert_eq!(
            sent as u64 + skipped,
            1024 * 1024 + 3,
            "every byte accounted"
        );
        assert!(skipped > 0);
        assert!(
            deltas.last().unwrap().text.ends_with("END"),
            "the newest bytes survive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_utf8_sequence_split_across_pushes_is_not_mangled() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        let bytes = "é✓".as_bytes();
        live.push(&bytes[..1]);
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(seen.lock().unwrap().is_empty(), "half a char waits");
        live.push(&bytes[1..]);
        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
        let text: String = seen
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.text.clone())
            .collect();
        assert_eq!(text, "é✓");
    }

    /// Regression: a command that printed and exited at once lost its last
    /// line when the flusher task had not run before the call ended.
    #[tokio::test(start_paused = true)]
    async fn dropping_sends_what_the_idle_flusher_had_not_reached() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        live.push(b"one\n");
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        tokio::time::sleep(FLUSH_INTERVAL * 2).await;
        // No await between the push and the drop: the flusher never runs.
        live.push(b"two\n");
        drop(live);
        let text: String = seen
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.text.clone())
            .collect();
        assert_eq!(text, "one\ntwo\n");
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_stops_delivery() {
        let (sink, seen) = collecting_sink();
        let live = LiveOutput::start(sink);
        live.push(b"one");
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        live.push(b"two");
        drop(live);
        tokio::time::sleep(FLUSH_INTERVAL * 5).await;
        let text: String = seen
            .lock()
            .unwrap()
            .iter()
            .map(|d| d.text.clone())
            .collect();
        assert_eq!(
            text, "one",
            "bytes pushed behind the interval die with the call"
        );
    }
}
