//! Bytes the process holds on the heap, counted by the allocator.
//!
//! [`Counting`] wraps the global allocator and adds every allocation's size
//! to a counter and takes every freed one off. With the allocator's own
//! figure for what it holds from the system, this tells live data apart from
//! memory that was freed and not yet given back (mimalloc keeps freed pages
//! for reuse): a broker at rest held 0.6–1.9 GB of heap after a few queries
//! while what it actually used was a fraction of that.
//!
//! The counter is spread over cache-line-padded slots, one per thread (by
//! thread, modulo the slot count), so threads allocating at once do not
//! contend on one cache line. A slot may go negative (memory allocated on one
//! thread and freed on another); only the sum means anything.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

const SLOTS: usize = 64;

#[repr(align(128))]
struct Slot(AtomicIsize);

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: Slot = Slot(AtomicIsize::new(0));
static COUNTS: [Slot; SLOTS] = [ZERO; SLOTS];
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static MY_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}

#[inline]
fn slot() -> &'static AtomicIsize {
    // `try_with`: during thread teardown the thread-local may be gone; such
    // frees count against slot 0.
    let i = MY_SLOT
        .try_with(|s| {
            let mut i = s.get();
            if i == usize::MAX {
                i = NEXT_SLOT.fetch_add(1, Ordering::Relaxed) % SLOTS;
                s.set(i);
            }
            i
        })
        .unwrap_or(0);
    &COUNTS[i].0
}

/// The global allocator `A`, counting the bytes it hands out.
pub struct Counting<A>(pub A);

// A global allocator can only be written with unsafe code; each method passes
// the call through unchanged and only counts.
#[allow(unsafe_code)]
unsafe impl<A: GlobalAlloc> GlobalAlloc for Counting<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { self.0.alloc(layout) };
        if !p.is_null() {
            slot().fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        p
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { self.0.alloc_zeroed(layout) };
        if !p.is_null() {
            slot().fetch_add(layout.size() as isize, Ordering::Relaxed);
        }
        p
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.dealloc(ptr, layout) };
        slot().fetch_sub(layout.size() as isize, Ordering::Relaxed);
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let p = unsafe { self.0.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            slot().fetch_add(new_size as isize - layout.size() as isize, Ordering::Relaxed);
        }
        p
    }
}

/// Bytes allocated and not yet freed, over every thread. 0 when the process
/// does not use [`Counting`].
pub fn live_bytes() -> u64 {
    COUNTS.iter().map(|s| s.0.load(Ordering::Relaxed)).sum::<isize>().max(0) as u64
}

/// Holders of memory that report their own size here, as they change it.
/// Caches that already publish a size gauge (SQL result and hot buffers,
/// search caches) are read from those instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// Recent WAL records each partition keeps for followers and consumers.
    WalTail,
    /// Produce batches admitted and not yet written (the produce budget).
    ProduceBuffers,
    /// The hot text index's segments (in-memory directories).
    HotText,
    /// The hot vector index's vectors.
    HotVector,
}

impl Part {
    pub const ALL: [Part; 4] = [Part::WalTail, Part::ProduceBuffers, Part::HotText, Part::HotVector];

    pub fn name(self) -> &'static str {
        match self {
            Part::WalTail => "wal_tail_cache",
            Part::ProduceBuffers => "produce_buffers",
            Part::HotText => "hot_text_index",
            Part::HotVector => "hot_vector_index",
        }
    }
}

static PARTS: [AtomicIsize; 4] = [
    AtomicIsize::new(0),
    AtomicIsize::new(0),
    AtomicIsize::new(0),
    AtomicIsize::new(0),
];

/// `part` grew by `delta` bytes (shrank, when negative).
#[inline]
pub fn adjust(part: Part, delta: isize) {
    PARTS[part as usize].fetch_add(delta, Ordering::Relaxed);
}

/// Bytes `part` reports holding.
pub fn part_bytes(part: Part) -> u64 {
    PARTS[part as usize].load(Ordering::Relaxed).max(0) as u64
}

/// A size reported to a [`Part`], kept by its holder: [`Reported::set`]
/// passes on the change since the last report, and dropping it takes the
/// last report back.
#[derive(Debug)]
pub struct Reported {
    part: Part,
    bytes: isize,
}

impl Reported {
    pub fn new(part: Part) -> Self {
        Self { part, bytes: 0 }
    }

    pub fn set(&mut self, bytes: usize) {
        let bytes = bytes as isize;
        if bytes != self.bytes {
            adjust(self.part, bytes - self.bytes);
            self.bytes = bytes;
        }
    }
}

impl Drop for Reported {
    fn drop(&mut self) {
        adjust(self.part, -self.bytes);
    }
}

static ALLOCATOR_HELD: std::sync::OnceLock<fn() -> u64> = std::sync::OnceLock::new();

/// How to read the bytes the allocator holds from the system (committed,
/// in use or not), set once by the binary that installs the allocator.
pub fn set_allocator_held(f: fn() -> u64) {
    let _ = ALLOCATOR_HELD.set(f);
}

/// The bytes the allocator holds from the system, if the binary said how to
/// read them.
pub fn allocator_held_bytes() -> Option<u64> {
    ALLOCATOR_HELD.get().map(|f| f())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::System;

    #[allow(unsafe_code)]
    #[test]
    fn what_is_allocated_and_freed_through_it_is_counted() {
        let a = Counting(System);
        let before = live_bytes();
        let layout = Layout::from_size_align(1 << 20, 8).unwrap();
        let p = unsafe { a.alloc(layout) };
        assert_eq!(live_bytes() - before, 1 << 20);
        let p = unsafe { a.realloc(p, layout, 3 << 20) };
        assert_eq!(live_bytes() - before, 3 << 20);
        // Freed on another thread: the sum is still right.
        let addr = p as usize;
        std::thread::spawn(move || unsafe {
            Counting(System).dealloc(addr as *mut u8, Layout::from_size_align(3 << 20, 8).unwrap())
        })
        .join()
        .unwrap();
        assert_eq!(live_bytes(), before);
    }

    #[test]
    fn a_reported_size_is_passed_on_and_taken_back_when_dropped() {
        let before = part_bytes(Part::HotVector);
        let mut r = Reported::new(Part::HotVector);
        r.set(1000);
        assert_eq!(part_bytes(Part::HotVector) - before, 1000);
        r.set(400);
        assert_eq!(part_bytes(Part::HotVector) - before, 400);
        drop(r);
        assert_eq!(part_bytes(Part::HotVector), before);
    }
}
