//! Stack space for recursive passes over statements (PG `check_stack_depth`, `max_stack_depth`).
//!
//! A statement becomes a tree that parsing, binding, planning, execution, cloning and dropping all
//! walk recursively. PostgreSQL accepts expressions several thousand levels deep, which needs more
//! stack than a thread usually has, and running out of stack kills the whole process.
//!
//! * [`deep`] runs a piece of work with [`STACK_SIZE`] bytes of stack. Every public entry point that
//!   can run, keep or drop statements goes through it, whatever thread the caller is on.
//! * [`check`] is called wherever a pass recurses and can return an error: 54001 once the part of the
//!   stack it may use is gone. What is left then is for the passes that cannot fail (`Clone`, `Drop`).
//!
//! Stack pages take memory only once they are touched, so an unused reservation costs address space.
#[cfg(not(target_family = "wasm"))]
use std::cell::Cell;

use crate::{PgError, Result, SqlState};

/// Stack a statement runs on. Frames of unoptimized builds are several times larger.
#[cfg(not(target_family = "wasm"))]
pub const STACK_SIZE: usize = if cfg!(debug_assertions) { 1 << 30 } else { 256 << 20 };

/// Bytes of stack PostgreSQL itself lets a backend use (`max_stack_depth` = 2MB, less what is in use
/// before a statement starts). Passes that model its limit add up the frames it would have.
pub const PG_STACK_BYTES: u32 = 2_091_600;

/// What [`check`] keeps free on a stack that [`deep`] did not provide (a crate used on its own).
#[cfg(not(target_family = "wasm"))]
const SMALL_RESERVE: usize = 128 << 10;

#[cfg(not(target_family = "wasm"))]
thread_local! {
    /// Stack that [`check`] keeps free for the passes that cannot fail.
    static RESERVE: Cell<usize> = const { Cell::new(SMALL_RESERVE) };
}

/// Run `f` with [`STACK_SIZE`] bytes of stack, switching stacks only when the current one is smaller.
/// WebAssembly has one stack of a fixed size, so `f` runs on it as is.
#[cfg(target_family = "wasm")]
pub fn deep<R>(f: impl FnOnce() -> R) -> R {
    f()
}

/// Run `f` with [`STACK_SIZE`] bytes of stack, switching stacks only when the current one is smaller.
/// WebAssembly has one stack of a fixed size, so `f` runs on it as is.
#[cfg(not(target_family = "wasm"))]
pub fn deep<R>(f: impl FnOnce() -> R) -> R {
    /// Puts the reserve back, also when `f` panics.
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            RESERVE.set(self.0);
        }
    }
    // A thread that was given a stack of that size has used a little of it.
    stacker::maybe_grow(STACK_SIZE / 8 * 7, STACK_SIZE, || {
        let _restore = Restore(RESERVE.replace(STACK_SIZE / 4));
        f()
    })
}

/// 54001 when a recursive pass has used three quarters of the stack [`deep`] gives it.
pub fn check() -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    if stacker::remaining_stack().is_some_and(|left| left < RESERVE.get()) {
        return Err(depth_error());
    }
    Ok(())
}

/// PG's error for a statement nested too deeply.
pub fn depth_error() -> PgError {
    PgError::new(SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
        "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
    )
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
    fn deep_switches_stacks_once() {
        deep(|| {
            let outer = stacker::remaining_stack();
            let inner = deep(stacker::remaining_stack);
            assert!(outer.zip(inner).is_some_and(|(o, i)| i <= o && o - i < 64 << 10));
        });
    }
}
