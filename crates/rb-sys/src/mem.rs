//! The process's own memory.

/// Hand the allocator's free pages back to the system, where the allocator
/// can: glibc keeps the heap of a large, short-lived parse for the life of
/// the process otherwise. Does nothing under another allocator (musl,
/// macOS), which only costs idle memory.
pub fn release_freed_heap() {
    crate::imp::release_freed_heap();
}
