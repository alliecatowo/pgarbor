//! Stack space for recursive passes over statements (PG `check_stack_depth`, `max_stack_depth`).
//!
//! A statement becomes a tree that parsing, binding, planning, execution, cloning and dropping all
//! walk recursively. PostgreSQL accepts expressions several thousand levels deep, which needs more
//! stack than a thread usually has, and running out of stack kills the whole process.
//!
//! * [`deep`] runs a piece of work with [`STACK_SIZE`] bytes of stack. Every public entry point that
//!   can run, keep or drop statements goes through it, whatever thread the caller is on. A thread
//!   keeps its large stack for the next call, unless a statement used much of it.
//! * [`check`] is called wherever a pass recurses and can return an error: 54001 once the part of the
//!   stack it may use is gone. What is left then is for the passes that cannot fail (`Clone`, `Drop`).
//!
//! Stack pages take memory only once they are touched, so the unused part of a stack costs address
//! space. WebAssembly has one stack of a fixed size: there `deep` changes nothing and `check` passes,
//! and the parser's limits are lower instead.
use crate::{PgError, Result, SqlState};

/// Stack a statement runs on. Frames of unoptimized builds are several times larger.
#[cfg(not(target_family = "wasm"))]
pub const STACK_SIZE: usize = if cfg!(debug_assertions) { 1 << 30 } else { 256 << 20 };

/// Bytes of stack PostgreSQL itself lets a backend use (`max_stack_depth` = 2MB, less what is in use
/// before a statement starts). Passes that model its limit add up the frames it would have.
pub const PG_STACK_BYTES: u32 = 2_091_600;

/// PG's error for a statement nested too deeply.
pub fn depth_error() -> PgError {
    PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
        "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
    )
}

/// Run `f` with [`STACK_SIZE`] bytes of stack (module docs). If the system has no room for a stack of
/// that size, `f` runs on the current one and [`check`] refuses what does not fit there.
pub fn deep<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(not(target_family = "wasm"))]
    return native::deep(f);
    #[cfg(target_family = "wasm")]
    f()
}

/// Run `f`, whose result is a tree for the current stack: with more stack if there is little left, but
/// with the limits of [`scaled`] that suit the current one, or the lowest that ordinary statements need.
pub fn borrowed<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(not(target_family = "wasm"))]
    return native::borrowed(f);
    #[cfg(target_family = "wasm")]
    f()
}

/// Say that much of the stack may get used where no [`check`] sees it, so that the thread does not keep
/// that memory for its next statement.
pub fn heavy_use() {
    #[cfg(not(target_family = "wasm"))]
    native::heavy_use();
}

/// `limit` on the levels of a recursion that cannot call [`check`], for the stack that is left: all of
/// it on a stack from [`deep`], in proportion on a smaller one or deep inside a statement.
pub fn scaled(limit: usize) -> usize {
    #[cfg(not(target_family = "wasm"))]
    return native::scaled(limit);
    #[cfg(target_family = "wasm")]
    limit
}

/// 54001 when a recursive pass has used three quarters of the stack [`deep`] gives it.
pub fn check() -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    if !native::has_room() {
        return Err(depth_error());
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
mod native {
    use std::cell::Cell;

    use super::STACK_SIZE;

    /// What [`has_room`] keeps free on a large stack, and on a stack [`deep`] did not provide (it
    /// found no memory, or a crate is used on its own).
    const RESERVE: usize = STACK_SIZE / 4;
    const SMALL_RESERVE: usize = 128 << 10;

    /// A statement that used more than this gives its stack back to the system afterwards.
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    const KEEP: usize = 1 << 20;

    #[derive(Clone, Copy)]
    struct Current {
        /// Lowest address of the large stack in use; 0 on the thread's own stack.
        low: usize,
        reserve: usize,
        /// Less room than this was left at some [`has_room`].
        deepest: usize,
        /// The most room [`scaled`] may count on.
        budget: usize,
    }

    thread_local! {
        static CURRENT: Cell<Current> =
            const { Cell::new(Current { low: 0, reserve: SMALL_RESERVE, deepest: usize::MAX, budget: FULL }) };
    }

    pub(super) fn remaining_from(low: usize, platform_remaining: Option<usize>) -> usize {
        if low == 0 {
            // `None`: the platform does not tell; fail safe to growing or switching the stack.
            platform_remaining.unwrap_or(0)
        } else {
            (stack_pointer() as usize).saturating_sub(low)
        }
    }

    fn remaining() -> usize {
        remaining_from(CURRENT.get().low, stacker::remaining_stack())
    }

    pub(super) fn has_room() -> bool {
        let left = remaining();
        let mut current = CURRENT.get();
        if left < current.deepest {
            current.deepest = left;
            CURRENT.set(current);
        }
        left >= current.reserve
    }

    pub(super) fn heavy_use() {
        CURRENT.set(Current { deepest: 0, ..CURRENT.get() });
    }

    /// Room that allows the whole of a limit. Less than [`has_room`] does, so that what is in use when
    /// a statement starts makes no difference.
    const FULL: usize = STACK_SIZE / 8 * 5;
    /// Room for a limit of 50 levels, where `sqlparser` stops by default, out of 10000.
    const LEAST: usize = FULL / 200;

    fn room() -> usize {
        let current = CURRENT.get();
        remaining().saturating_sub(current.reserve).min(current.budget)
    }

    pub(super) fn scaled(limit: usize) -> usize {
        // In KB: the product fits in 64 bits, and in 32 for the limits in use.
        limit.saturating_mul(room() >> 10) / (FULL >> 10)
    }

    pub(super) fn borrowed<R>(f: impl FnOnce() -> R) -> R {
        if room() >= LEAST {
            return f();
        }
        deep(|| {
            let _restore = Restore::after(Current { budget: LEAST, ..CURRENT.get() });
            f()
        })
    }

    /// Puts the previous state back, also when the work panics.
    struct Restore(Current);

    impl Restore {
        fn after(next: Current) -> Restore {
            Restore(CURRENT.replace(next))
        }
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            let done = CURRENT.get();
            if done.low == self.0.low {
                self.0.deepest = self.0.deepest.min(done.deepest);
            }
            CURRENT.set(self.0);
        }
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub(super) use switching::deep;
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    use switching::stack_pointer;

    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub(super) mod switching {
        use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
        use std::ptr::{null_mut, NonNull};

        use super::*;

        pub(super) fn stack_pointer() -> *mut u8 {
            psm::stack_pointer()
        }

        /// Memory for a stack, with a page without access at its low end, where it would overflow.
        struct Stack {
            map: NonNull<u8>,
        }

        impl Stack {
            /// At least the page size of every supported system.
            const GUARD: usize = 64 << 10;

            fn new() -> Option<Stack> {
                // SAFETY: a new private mapping at an address the system chooses touches no memory in use.
                let map = unsafe {
                    libc::mmap(
                        null_mut(),
                        STACK_SIZE,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
                        -1,
                        0,
                    )
                };
                if map == libc::MAP_FAILED {
                    return None;
                }
                let stack = Stack { map: NonNull::new(map.cast())? };
                // SAFETY: the range is the page-aligned start of the mapping made above, which nothing uses yet.
                let guarded = unsafe { libc::mprotect(map, Self::GUARD, libc::PROT_NONE) } == 0;
                guarded.then_some(stack)
            }

            fn low(&self) -> usize {
                self.map.as_ptr() as usize + Self::GUARD
            }

            fn run<R>(&self, f: impl FnOnce() -> R) -> R {
                // SAFETY: base and size are multiples of 64KB inside a readable and writable mapping that `self` keeps
                // alive for the whole call. `deep` gives a stack to one call at a time. The callback cannot unwind.
                let result = unsafe {
                    psm::on_stack(self.low() as *mut u8, STACK_SIZE - Self::GUARD, || catch_unwind(AssertUnwindSafe(f)))
                };
                result.unwrap_or_else(|panic| resume_unwind(panic))
            }
        }

        impl Drop for Stack {
            fn drop(&mut self) {
                // SAFETY: the mapping was made with this size in `new`, and `run` borrows `self`, so nothing runs on it.
                unsafe { libc::munmap(self.map.as_ptr().cast(), STACK_SIZE) };
            }
        }

        thread_local! {
            /// The thread's large stack while nothing runs on it.
            static SPARE: Cell<Option<Stack>> = const { Cell::new(None) };
        }

        #[cfg(test)]
        pub(in super::super) fn keeps_stack() -> bool {
            let spare = SPARE.take();
            let keeps = spare.is_some();
            SPARE.set(spare);
            keeps
        }

        pub(in super::super) fn deep<R>(f: impl FnOnce() -> R) -> R {
            // Already on a large stack with little of it used, as when one entry point calls another.
            if remaining() >= STACK_SIZE / 8 * 7 {
                let _restore = Restore::after(Current { reserve: RESERVE, ..CURRENT.get() });
                return f();
            }
            // The spare is out of reach while the thread's locals are being dropped.
            let Some(stack) = SPARE.try_with(Cell::take).ok().flatten().or_else(Stack::new) else {
                return f();
            };
            let restore = Restore::after(Current { low: stack.low(), reserve: RESERVE, deepest: usize::MAX, budget: FULL });
            let result = stack.run(f);
            let untouched = CURRENT.get().deepest;
            drop(restore);
            if untouched >= STACK_SIZE - KEEP {
                let _ = SPARE.try_with(|spare| spare.set(Some(stack)));
            }
            result
        }
    }

    #[cfg(not(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64"))))]
    fn stack_pointer() -> *mut u8 {
        std::ptr::null_mut()
    }

    #[cfg(not(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64"))))]
    pub(super) fn deep<R>(f: impl FnOnce() -> R) -> R {
        stacker::maybe_grow(STACK_SIZE / 8 * 7, STACK_SIZE, || {
            let _restore = Restore::after(Current { reserve: RESERVE, ..CURRENT.get() });
            f()
        })
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;

    /// Levels reached before [`check`] stops the recursion.
    fn recurse(level: u32) -> u32 {
        let frame = std::hint::black_box([0u8; 1024]);
        match check() {
            Ok(()) => recurse(level + 1) + u32::from(frame[0]),
            Err(e) => {
                assert_eq!((e.sqlstate, e.message.as_str()), (SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded"));
                level
            }
        }
    }

    #[test]
    fn check_stops_before_either_stack_ends() {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let small = recurse(0);
                assert!(small < 1024);
                assert!(deep(|| recurse(0)) > 20 * small);
                // Back on the small stack, with its own reserve.
                assert_eq!(recurse(0), small);
                assert!(std::panic::catch_unwind(|| deep(|| std::panic::resume_unwind(Box::new(())))).is_err());
                assert_eq!(recurse(0), small);
            })
            .expect("thread")
            .join()
            .expect("no overflow");
    }

    #[test]
    fn limits_fit_the_stack() {
        assert_eq!(deep(|| scaled(10_000)), 10_000);
        let small = std::thread::Builder::new().stack_size(2 << 20).spawn(|| scaled(10_000)).expect("thread");
        assert!((1..200).contains(&small.join().expect("no error")));
    }

    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[test]
    fn a_heavily_used_stack_is_not_kept() {
        use super::native::switching::keeps_stack;
        deep(|| check().is_ok());
        assert!(keeps_stack());
        deep(heavy_use);
        assert!(!keeps_stack());
        // Also when a nested entry point used it.
        deep(|| deep(heavy_use));
        assert!(!keeps_stack());
        deep(|| check().is_ok());
        assert!(keeps_stack());
    }

    #[test]
    fn a_small_stack_borrows_what_ordinary_statements_need() {
        for size in [192 << 10, 512 << 10, 2 << 20] {
            let limit = std::thread::Builder::new().stack_size(size).spawn(|| borrowed(|| scaled(10_000))).expect("thread");
            assert!((49..200).contains(&limit.join().expect("no error")), "{size}");
        }
        assert_eq!(deep(|| borrowed(|| scaled(10_000))), 10_000);
    }

    /// Address of a local of the caller's frame, more or less.
    fn here() -> usize {
        std::ptr::from_ref(std::hint::black_box(&0u8)) as usize
    }

    #[test]
    fn deep_switches_stacks_once() {
        let (outer, inner) = deep(|| (here(), deep(here)));
        assert!(outer.abs_diff(inner) < 64 << 10, "switched again");
    }

    #[test]
    #[cfg(all(any(target_os = "linux", target_os = "macos"), any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn a_stack_is_reused_until_much_of_it_was_used() {
        let first = deep(here);
        assert!(first.abs_diff(deep(here)) < 4096);
        assert!(deep(|| recurse(0)) > 0);
        assert!(deep(|| deep(|| 7)) == 7);
    }

    #[test]
    fn unknown_platform_remaining_fails_safe_to_zero() {
        assert_eq!(native::remaining_from(0, None), 0);
        assert_eq!(native::remaining_from(0, Some(4096)), 4096);
        assert!(native::remaining_from(1, None) > 0);
    }
}
