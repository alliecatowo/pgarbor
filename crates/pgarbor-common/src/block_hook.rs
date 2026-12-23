//! What a statement does just before its thread sleeps on a lock. PostgreSQL sends each message when
//! it is raised, so whatever the statement already said has to reach the client before the wait.
//! Engine work runs on the session's own thread, so a thread-local is enough.

use std::cell::RefCell;
use std::rc::Rc;

thread_local! {
    static HOOK: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Restores the previous hook when dropped.
pub struct HookGuard(Option<Rc<dyn Fn()>>);

/// Run `hook` before each sleep on this thread for as long as the guard lives.
#[must_use]
pub fn install(hook: Rc<dyn Fn()>) -> HookGuard {
    HookGuard(HOOK.with(|h| h.replace(Some(hook))))
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        let old = self.0.take();
        HOOK.with(|h| *h.borrow_mut() = old);
    }
}

/// The thread is about to sleep.
pub fn about_to_block() {
    let hook = HOOK.with(|h| h.borrow().clone());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    #[test]
    fn a_hook_runs_only_while_its_guard_lives() {
        let calls = Rc::new(Cell::new(0));
        let seen = calls.clone();
        let guard = super::install(Rc::new(move || seen.set(seen.get() + 1)));
        super::about_to_block();
        drop(guard);
        super::about_to_block();
        assert_eq!(calls.get(), 1);
    }
}
