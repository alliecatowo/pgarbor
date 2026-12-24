//! How much memory a piece of work took, for `EXPLAIN (MEMORY)`. A program that installs
//! [`CountingAllocator`] can be asked; while nobody asks, the allocator costs one load per call.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Measurements that are running, in all threads.
static MEASURING: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static LIVE: Cell<i64> = const { Cell::new(0) };
    static PEAK: Cell<i64> = const { Cell::new(0) };
    static CALLS: Cell<u64> = const { Cell::new(0) };
}

/// Bytes a piece of work still holds at its end, and the most it held at any time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryUse {
    pub used: u64,
    pub allocated: u64,
}

/// The system allocator, counting what each thread takes while it is asked to.
pub struct CountingAllocator;

fn count(bytes: i64) {
    if MEASURING.load(Ordering::Relaxed) == 0 {
        return;
    }
    // A thread that is ending has no counters left.
    let _ = LIVE.try_with(|live| {
        live.set(live.get().saturating_add(bytes));
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(live.get())));
    });
    let _ = CALLS.try_with(|calls| calls.set(calls.get().wrapping_add(1)));
}

// SAFETY: every request is passed to `System` unchanged; counting allocates nothing.
// Not inlined: link-time optimization would copy the counting into every place that allocates or frees.
unsafe impl GlobalAlloc for CountingAllocator {
    #[inline(never)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as i64);
        // SAFETY: the caller keeps the contract of `alloc`.
        unsafe { System.alloc(layout) }
    }

    #[inline(never)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as i64);
        // SAFETY: the caller keeps the contract of `alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    #[inline(never)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(-(layout.size() as i64));
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    #[inline(never)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size as i64 - layout.size() as i64);
        // SAFETY: the caller keeps the contract of `realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// Run `work` and measure what this thread allocated for it. `None` in a program without the
/// counting allocator, which has nothing to tell.
pub fn measure<T>(work: impl FnOnce() -> T) -> (T, Option<MemoryUse>) {
    MEASURING.fetch_add(1, Ordering::Relaxed);
    // Ends the measurement however `work` ends.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            MEASURING.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let done = Done;
    let outer_peak = PEAK.with(Cell::get);
    let (start, calls) = (LIVE.with(Cell::get), CALLS.with(Cell::get));
    PEAK.with(|peak| peak.set(start));
    let result = work();
    let used = LIVE.with(Cell::get).saturating_sub(start).max(0) as u64;
    let allocated = PEAK.with(Cell::get).saturating_sub(start).max(0) as u64;
    PEAK.with(|peak| peak.set(peak.get().max(outer_peak)));
    drop(done);
    // Planning allocates, so no counted call means no counting allocator.
    let counted = CALLS.with(Cell::get) != calls;
    (result, counted.then_some(MemoryUse { used, allocated: allocated.max(used) }))
}
