//! `replace` builds its result without keeping a list of the pieces of its input.

mod support;

use pgarbor::Database;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use support::{seen, session};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The system allocator, keeping the number of bytes in use and its highest value.
struct Counting;

// SAFETY: every call goes to the system allocator with the arguments it got.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: `layout` is forwarded unchanged from `GlobalAlloc::alloc`, whose caller
        // guarantees it has non-zero size.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: `ptr` and `layout` are forwarded unchanged from `GlobalAlloc::dealloc`, whose
        // caller guarantees `ptr` was allocated by `System::alloc` with this exact `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The only test of this binary, so that no other one allocates beside it.
#[test]
fn replacing_a_frequent_substring_takes_little_memory() {
    const LEN: usize = 4_000_000;
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    assert_eq!(seen(&mut s, &format!("SELECT length(replace(repeat('a', {LEN}), 'a', ''))")), "0");
    let used = PEAK.load(Ordering::Relaxed) - before;
    assert!(used < 8 * LEN, "{used} bytes to empty a value of {LEN}");
}
