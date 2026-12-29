//! How much memory a piece of work took, for `EXPLAIN (MEMORY)`. A program that installs
//! [`CountingAllocator`] can be asked; while nobody asks, the allocator costs one load per call.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Measurements that are running, in all threads.
static MEASURING: AtomicUsize = AtomicUsize::new(0);
/// Guards against TLS initialization re-entering `CountingAllocator` on the first allocation.
static IN_COUNT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static LIVE: Cell<i128> = const { Cell::new(0) };
    static PEAK: Cell<i128> = const { Cell::new(0) };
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

struct ReentryGuard;

impl ReentryGuard {
    fn try_enter() -> Option<Self> {
        IN_COUNT
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ReentryGuard {
    fn drop(&mut self) {
        IN_COUNT.store(false, Ordering::Release);
    }
}

fn count_delta(delta: i128) {
    if MEASURING.load(Ordering::Relaxed) == 0 {
        return;
    }
    let Some(_guard) = ReentryGuard::try_enter() else {
        return;
    };
    // A thread that is ending has no counters left.
    let _ = LIVE.try_with(|live| {
        let next = live.get().saturating_add(delta);
        live.set(next);
        let _ = PEAK.try_with(|peak| peak.set(peak.get().max(next)));
    });
    let _ = CALLS.try_with(|calls| calls.set(calls.get().wrapping_add(1)));
}

fn to_i128(bytes: usize) -> i128 {
    i128::try_from(bytes).unwrap_or(i128::MAX)
}

fn count_add(bytes: usize) {
    count_delta(to_i128(bytes));
}

fn count_sub(bytes: usize) {
    count_delta(to_i128(bytes).saturating_neg());
}

fn count_alloc_result(ptr: *mut u8, size: usize) {
    if !ptr.is_null() {
        count_add(size);
    }
}

fn count_realloc_result(new_ptr: *mut u8, old_size: usize, new_size: usize) {
    if new_ptr.is_null() {
        return;
    }
    if new_size >= old_size {
        count_add(new_size - old_size);
    } else {
        count_sub(old_size - new_size);
    }
}

fn clamp_u64(value: i128) -> u64 {
    if value <= 0 {
        0
    } else {
        u64::try_from(value).unwrap_or(u64::MAX)
    }
}

// SAFETY: every request is passed to `System` unchanged; counting allocates nothing and is
// guarded against TLS re-entrancy. Not inlined: link-time optimization would copy the counting
// into every place that allocates or frees.
unsafe impl GlobalAlloc for CountingAllocator {
    #[inline(never)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc`.
        let ptr = unsafe { System.alloc(layout) };
        count_alloc_result(ptr, layout.size());
        ptr
    }

    #[inline(never)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc_zeroed`.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        count_alloc_result(ptr, layout.size());
        ptr
    }

    #[inline(never)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(ptr, layout) };
        if !ptr.is_null() {
            count_sub(layout.size());
        }
    }

    #[inline(never)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `realloc`.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        count_realloc_result(new_ptr, layout.size(), new_size);
        new_ptr
    }
}

/// Run `work` and measure what this thread allocated for it. `None` in a program without the
/// counting allocator, which has nothing to tell.
pub fn measure<T>(work: impl FnOnce() -> T) -> (T, Option<MemoryUse>) {
    // Touch TLS before enabling counting so this thread's slots are already initialized.
    let outer_peak = PEAK.with(Cell::get);
    let (start, calls) = (LIVE.with(Cell::get), CALLS.with(Cell::get));
    PEAK.with(|peak| peak.set(start));
    MEASURING.fetch_add(1, Ordering::Relaxed);
    // Ends the measurement however `work` ends.
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            MEASURING.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let done = Done;
    let result = work();
    let used = clamp_u64(LIVE.with(Cell::get).saturating_sub(start));
    let allocated = clamp_u64(PEAK.with(Cell::get).saturating_sub(start));
    PEAK.with(|peak| peak.set(peak.get().max(outer_peak)));
    drop(done);
    // Planning allocates, so no counted call means no counting allocator.
    let counted = CALLS.with(Cell::get) != calls;
    (result, counted.then_some(MemoryUse { used, allocated: allocated.max(used) }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Tests exercise the process-global `IN_COUNT` re-entrancy guard.
    static TEST_MU: Mutex<()> = Mutex::new(());

    #[test]
    fn alloc_and_realloc_ignore_null_results() {
        let _lock = TEST_MU.lock().unwrap_or_else(|e| e.into_inner());
        let (_, usage) = measure(|| {
            count_alloc_result(std::ptr::null_mut(), 4096);
            count_realloc_result(std::ptr::null_mut(), 64, 8192);
        });
        assert_eq!(usage, None);

        let mut byte = 0u8;
        let ptr: *mut u8 = &mut byte;
        let (_, usage) = measure(|| {
            count_alloc_result(ptr, 128);
            count_realloc_result(ptr, 128, 256);
            count_realloc_result(std::ptr::null_mut(), 256, 4096);
            count_realloc_result(ptr, 256, 64);
        });
        assert_eq!(usage, Some(MemoryUse { used: 64, allocated: 256 }));
        // Clean up the test thread's synthetic LIVE balance.
        LIVE.with(|live| live.set(0));
        PEAK.with(|peak| peak.set(0));
    }

    #[test]
    fn large_usize_does_not_truncate_to_negative_i64() {
        let _lock = TEST_MU.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(to_i128(usize::MAX), usize::MAX as i128);
        assert!(to_i128(usize::MAX) > 0);
        let (_, usage) = measure(|| {
            count_add(usize::MAX);
            count_sub(usize::MAX);
        });
        assert_eq!(usage, Some(MemoryUse { used: 0, allocated: u64::MAX }));
    }

    #[test]
    fn reentry_guard_skips_nested_count() {
        let _lock = TEST_MU.lock().unwrap_or_else(|e| e.into_inner());
        let (_, usage) = measure(|| {
            let guard = ReentryGuard::try_enter().expect("outer guard acquired");
            count_add(1024);
            drop(guard);
            count_add(64);
            count_sub(64);
        });
        assert_eq!(usage, Some(MemoryUse { used: 0, allocated: 64 }));
    }
}
