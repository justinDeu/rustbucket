//! What a streamed delta holds while it waits in a connection's queue,
//! measured with a counting allocator (a test binary of its own, so the
//! allocator counts nothing else). The connection's byte bound charges each
//! small queued frame `bus::small_frame_cost`; this keeps that figure at or
//! above what a frame really holds, for a short delta and a long one.

use rb_engine::bus::{FRAME_OVERHEAD, SessionBus, Writer, small_frame_cost};
use rb_ipc::ServerEvent;
use rb_schema::status::StatusSnapshot;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering};

struct Counting;

static LIVE: AtomicIsize = AtomicIsize::new(0);
static BLOCKS: AtomicIsize = AtomicIsize::new(0);

// SAFETY: every call goes to the system allocator unchanged; the counters
// only observe the sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as isize, Ordering::Relaxed);
        BLOCKS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        BLOCKS.fetch_sub(1, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(
            new_size as isize - layout.size() as isize,
            Ordering::Relaxed,
        );
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// What one queued delta of `text` holds, malloc's headers included, and
/// its line's length, as the bus queues it for a socket's writer.
fn queued(text: &str) -> (usize, usize) {
    let bus = SessionBus::with_epoch("b23c3d5c-0b3e-4f63-9a58-0d6a4f3b9e11", 1);
    bus.seed_status(StatusSnapshot::default());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (writer, meter) = Writer::bounded(tx, usize::MAX - 1);
    bus.attach(writer);
    let turn = "ebb47f93-0c55-4c9e-8a53-2f1d3a6f0c11";
    let send = |n: usize| {
        for _ in 0..n {
            bus.send_in_turn(ServerEvent::AssistantTextDelta { text: text.into() }, turn);
        }
    };
    // Fill the replay ring first: past it, a queued frame is the only owner
    // of its message.
    send(4200);
    let (live, blocks) = (LIVE.load(Ordering::Relaxed), BLOCKS.load(Ordering::Relaxed));
    // Within the writer's bound on queued lines, which would cut it.
    let n = ((64 << 20) / (text.len() + 100)).clamp(1000, 10_000);
    send(n);
    assert!(!meter.cut(), "the writer took every frame");
    let per_frame = (LIVE.load(Ordering::Relaxed) - live) as usize / n;
    let per_frame_blocks = (BLOCKS.load(Ordering::Relaxed) - blocks) as f64 / n as f64;
    // glibc adds a header of 8 bytes and rounds to 16 per block.
    let held = per_frame + (per_frame_blocks * 16.0).ceil() as usize;
    rx.try_recv().unwrap(); // the stream's header
    rx.try_recv().unwrap(); // the first delta names its turn
    let line = rx.try_recv().unwrap().line().unwrap().len();
    (held, line)
}

/// One test, so no other test's allocations land in the counters.
#[test]
fn a_queued_delta_holds_no_more_than_the_bound_charges() {
    for len in [6, 200, 400, 1000, 4096, 30_000] {
        let text = "x".repeat(len);
        let (held, line) = queued(&text);
        let charged = small_frame_cost(line - 1);
        println!(
            "a queued delta of {} text bytes holds {held} bytes; its line is {line}, \
             the bound charges {charged}",
            text.len()
        );
        assert!(
            charged >= held,
            "{} text bytes: charged {charged} < held {held}",
            text.len()
        );
    }
    // The overhead is not padded past need: a short delta's figure is close.
    let (held, line) = queued("token ");
    assert!(
        small_frame_cost(line - 1) < 2 * held,
        "FRAME_OVERHEAD {FRAME_OVERHEAD}"
    );
}
