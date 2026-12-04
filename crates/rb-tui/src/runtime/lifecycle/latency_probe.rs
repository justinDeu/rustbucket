//! Test-only PTY protocol. OSC payloads contain counts/timestamps, never text.
use super::*;
use std::io::Write;

thread_local! {
    static ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn monotonic_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_MONOTONIC shares Python time.monotonic_ns()'s origin on Linux.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) },
        0
    );
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

fn setting(name: &str) -> usize {
    std::env::var(name)
        .expect("missing probe setting")
        .parse()
        .expect("invalid probe setting")
}

pub(super) struct Probe {
    seq: usize,
    expected: usize,
    server_deltas: u64,
    frames: u64,
    ready: bool,
    pub(super) errors: usize,
}

impl Probe {
    pub(super) fn active() -> Option<Self> {
        ENABLED.get().then(|| Self {
            seq: 0,
            expected: setting("RB_LATENCY_SAMPLES"),
            server_deltas: 0,
            frames: 0,
            ready: false,
            errors: 0,
        })
    }

    fn marker(&self, phase: &str, rt: &TuiRuntime, timestamp: u64) -> Result<()> {
        let protected = rt
            .lua
            .eval_json("return _rb_latency_failures")?
            .as_u64()
            .ok_or_else(|| anyhow!("probe counter missing"))?;
        let diagnostics = rt.diagnostics.all().len();
        let value = serde_json::json!({"phase": phase, "seq": self.seq,
            "ns": timestamp, "input_len": rt.surface.input.text.chars().count(),
            "errors": self.errors, "protected_errors": protected, "diagnostics": diagnostics,
            "server_deltas": self.server_deltas, "frames": self.frames});
        let mut out = std::io::stdout().lock();
        write!(out, "\x1b]777;rb-latency;{value}\x07")?;
        out.flush()?;
        anyhow::ensure!(
            self.errors == 0 && protected == 0 && diagnostics == 0,
            "latency probe observed errors"
        );
        Ok(())
    }

    pub(super) fn dequeued(&mut self, rt: &TuiRuntime, key: KeyEvent) -> Result<()> {
        let timestamp = monotonic_ns();
        anyhow::ensure!(
            key.kind == KeyEventKind::Press
                && key.code == KeyCode::Char('x')
                && key.modifiers == KeyModifiers::NONE,
            "unexpected probe input"
        );
        self.seq += 1;
        self.marker("dequeue", rt, timestamp)
    }

    pub(super) fn server_event(&mut self, event: &ServerEvent) {
        self.server_deltas += u64::from(matches!(event, ServerEvent::AssistantTextDelta { .. }));
    }

    pub(super) fn flushed(&mut self, rt: &TuiRuntime) -> Result<bool> {
        // Terminal::draw flushes its backend before returning. Capture before
        // validation/OSC serialization, which is probe overhead, not draw time.
        let timestamp = monotonic_ns();
        self.frames += 1;
        let transcript = rt.surface.panel_state.get("transcript");
        let loading = transcript
            .and_then(|v| v.get("loading"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        anyhow::ensure!(
            loading
                || transcript
                    .and_then(|v| v.get("total_rows"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
                    > 0,
            "probe transcript was not rendered"
        );
        anyhow::ensure!(
            rt.surface.input.text.chars().count() == self.seq,
            "probe inserted character count mismatch"
        );
        if let Some(phase) = frame_phase(self.seq, loading, &mut self.ready) {
            self.marker(phase, rt, timestamp)?;
        }
        Ok(self.seq == self.expected)
    }
}

fn frame_phase(seq: usize, loading: bool, ready: &mut bool) -> Option<&'static str> {
    if seq > 0 {
        return Some("flush");
    }
    if loading || *ready {
        return None;
    }
    *ready = true;
    Some("ready")
}

/// Run only via scripts/tui-terminal-bench.py, in a fresh PTY process.
#[tokio::test(flavor = "current_thread")]
#[ignore = "PTY latency driver; requires isolated runner"]
async fn terminal_latency_driver() {
    assert_eq!(std::env::var("RB_LATENCY_DRIVER").as_deref(), Ok("1"));
    if cfg!(debug_assertions) {
        panic!("use an optimized release test binary");
    }
    let samples = setting("RB_LATENCY_SAMPLES");
    assert!(samples > 0);
    let history = setting("RB_LATENCY_HISTORY");
    let stream_ms = setting("RB_LATENCY_STREAM_MS");
    let (link, mut daemon) = rb_client::link::memory_link(super::super::tests::TEST_BUILD);
    let mut rt = super::super::tests::make_runtime_with_client(link);
    rt.surface.mode = "insert".into();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    rt.dictation_tx = tx;
    rt.dictation_rx = rx;
    // Independent synthetic fixture v1: each turn has 2 messages, Markdown
    // prose and a Rust fence. No session logs, plugins or user configuration.
    use rb_ipc::{ContentBlock, Role, TranscriptMessage};
    rt.snapshot.transcript.messages = (0..history).flat_map(|n| [
        TranscriptMessage::user_text(format!("Explain synthetic cache step {n}.")),
        TranscriptMessage::new(Role::Assistant, vec![ContentBlock::Text {
            text: format!("## Cache step {n}\n\nA **bounded** cache uses `get`.\n\n- Read the entry\n- Return the value\n\n```rust\nfn get() -> usize {{ {n} }}\n```\n"),
        }]),
    ]).collect();
    rt.lua
        .eval_json(
            r#"
        _rb_latency_failures = 0
        local original = pcall
        pcall = function(...)
            local r = table.pack(original(...))
            if not r[1] then _rb_latency_failures = _rb_latency_failures + 1 end
            return table.unpack(r, 1, r.n)
        end
        return true
    "#,
        )
        .unwrap();
    if stream_ms > 0 {
        super::super::tests::simulate_turn_in_progress(&mut rt);
    }
    // An independent runtime keeps generating daemon traffic while the UI
    // thread is busy painting, as a real daemon would.
    let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
    let producer = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async move {
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    request = daemon.next_request() => { if request.is_none() { break; } }
                    _ = tokio::time::sleep(Duration::from_millis(stream_ms.max(1) as u64)), if stream_ms > 0 => {
                        daemon.push(ServerEvent::AssistantTextDelta { text: " cache".into() });
                    }
                }
            }
        });
    });
    ENABLED.set(true);
    let terminal = terminal::enter(false);
    let result = rt.run_loop(terminal).await;
    terminal::restore();
    ENABLED.set(false);
    let _ = stop.send(());
    producer.join().expect("probe producer failed");
    assert!(result.is_ok(), "latency driver failed");
    assert_eq!(rt.surface.input.text.chars().count(), samples);
}
