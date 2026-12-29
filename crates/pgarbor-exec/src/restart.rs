//! What a statement changes outside the transaction's rows, undone with them when the statement is given up to
//! be run again (amendment pgarbor-restart-01): settings, NOTIFY, large object descriptors and cursors.

use std::cell::{Cell, RefCell};

use pgarbor_common::{PgError, Severity};

use crate::context::{reaches_client, ExecContext};

/// The notices of the running statement that the session sent ahead of its result, before a lock wait.
#[derive(Default)]
pub struct SentAhead {
    pub client_min: RefCell<String>,
    /// Notices still to come that the client already has from an attempt given up.
    pub skip: Cell<usize>,
    /// Notices sent ahead by this execution.
    pub sent: Cell<usize>,
    /// How often the queue was emptied to send ahead.
    pub drains: Cell<usize>,
}

impl SentAhead {
    /// Take out of `notices` those the client has from an attempt given up.
    pub fn drop_sent(&self, notices: &mut Vec<PgError>) {
        notices.retain(|n| !self.take_sent(n.severity));
    }

    /// Whether the client has the next notice, of `severity`. Asked for each notice once, in order.
    pub fn take_sent(&self, severity: Severity) -> bool {
        let sent = self.skip.get() > 0 && reaches_client(severity, &self.client_min.borrow());
        if sent {
            self.skip.set(self.skip.get() - 1);
        }
        sent
    }
}

/// Where the notices stood when an attempt began.
struct Notices {
    queued: usize,
    reaching: usize,
    skip: usize,
    sent: usize,
    drains: usize,
}

impl Notices {
    fn mark(cx: &ExecContext) -> Self {
        let ahead = &cx.stmt.sent_ahead;
        let min = ahead.client_min.borrow();
        let queue = cx.se.notices.borrow();
        Notices {
            queued: queue.len(),
            reaching: queue.iter().filter(|n| reaches_client(n.severity, &min)).count(),
            skip: ahead.skip.get(),
            sent: ahead.sent.get(),
            drains: ahead.drains.get(),
        }
    }

    /// The next attempt raises the notices of this one again: drop those not sent yet, skip the others.
    fn unraise(self, cx: &ExecContext) {
        let ahead = &cx.stmt.sent_ahead;
        let mut queue = cx.se.notices.borrow_mut();
        if ahead.drains.get() == self.drains {
            queue.truncate(self.queued);
            return;
        }
        // Everything queued before the attempt has left the queue, so what is in it is the attempt's.
        queue.clear();
        let gone = ahead.sent.get().saturating_sub(self.sent) + self.skip.saturating_sub(ahead.skip.get());
        ahead.skip.set(ahead.skip.get() + gone.saturating_sub(self.reaching));
    }
}

/// One attempt at a statement of a routine, which the routine runs again by itself. It is given up, with
/// everything it did, if it fails to be run again and `again` agrees; the flag returned says so. A
/// statement that ended a transaction is never given up.
pub(crate) fn attempt<T>(
    cx: &mut ExecContext,
    again: impl FnOnce(&ExecContext) -> bool,
    run: impl FnOnce(&mut ExecContext) -> pgarbor_common::Result<T>,
) -> pgarbor_common::Result<(pgarbor_common::Result<T>, bool)> {
    let boundaries = cx.stmt.boundaries;
    let notices = Notices::mark(cx);
    let mark = cx.txn.mark_attempt()?;
    let deferred = cx.stmt.deferred.begin_level();
    let level = begin(cx)?;
    let out = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(cx))) {
        Ok(out) => out,
        Err(payload) => {
            let abandoned = cx.stmt.boundaries == boundaries;
            match abandoned {
                true => cx.stmt.deferred.rollback_level(deferred),
                false => cx.stmt.deferred.release_level(deferred),
            }
            let _ = end(cx, level, abandoned);
            let _ = cx.txn.end_attempt(mark, abandoned);
            if abandoned {
                notices.unraise(cx);
            }
            std::panic::resume_unwind(payload);
        }
    };
    let restart = matches!(&out, Err(e) if crate::error::is_catalog_retry(e));
    let abandoned = restart && cx.stmt.boundaries == boundaries && again(cx);
    match abandoned {
        true => cx.stmt.deferred.rollback_level(deferred),
        false => cx.stmt.deferred.release_level(deferred),
    }
    let ended = end(cx, level, abandoned);
    cx.txn.end_attempt(mark, abandoned)?;
    ended?;
    if abandoned {
        notices.unraise(cx);
    }
    Ok((out, abandoned))
}

/// The level opened before an attempt.
#[must_use = "an attempt is ended"]
pub struct Level {
    /// [`crate::context::StmtState::boundaries`] when the level was opened.
    boundaries: u64,
}

pub fn begin(cx: &mut ExecContext) -> pgarbor_common::Result<Level> {
    cx.se.guc.push_nest()?;
    crate::large_object::begin_block(cx.se.services.backend_pid());
    cx.se.services.subtransaction_started();
    crate::cursors::begin_level(cx.se.services.session_key(), None);
    Ok(Level { boundaries: cx.stmt.boundaries })
}

pub fn end(cx: &mut ExecContext, level: Level, abandoned: bool) -> pgarbor_common::Result<()> {
    crate::large_object::end_block(cx.se.services.backend_pid(), abandoned);
    cx.se.services.subtransaction_ended(abandoned);
    crate::cursors::end_block(cx.se.services.session_key(), abandoned);
    // A statement that ended the transaction it began in (CONCURRENTLY, COMMIT in a procedure) left its
    // settings level behind with it.
    match level.boundaries == cx.stmt.boundaries {
        true if abandoned => cx.se.guc.pop_nest(),
        true => cx.se.guc.release_nest(),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{EngineServices, GucAccess, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_types::IoConfig;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct NestTracker {
        pushed: Cell<usize>,
        popped: Cell<usize>,
        released: Cell<usize>,
        sub_ended: RefCell<Vec<bool>>,
    }

    impl GucAccess for NestTracker {
        fn get(&self, _name: &str) -> Option<String> { None }
        fn set(&self, _name: &str, value: &str, _is_local: bool) -> pgarbor_common::Result<String> { Ok(value.to_string()) }
        fn check_setting(&self, _name: &str, _value: &str) -> pgarbor_common::Result<()> { Ok(()) }
        fn check_reset(&self, _name: &str) -> pgarbor_common::Result<()> { Ok(()) }
        fn check_parameter_name(&self, _name: &str) -> pgarbor_common::Result<()> { Ok(()) }
        fn settings(&self) -> pgarbor_common::Result<Vec<pgarbor_catalog::session::SettingRow>> { Ok(Vec::new()) }
        fn push_nest(&self) -> pgarbor_common::Result<()> {
            self.pushed.set(self.pushed.get() + 1);
            Ok(())
        }
        fn pop_nest(&self) -> pgarbor_common::Result<()> {
            self.popped.set(self.popped.get() + 1);
            Ok(())
        }
        fn release_nest(&self) -> pgarbor_common::Result<()> {
            self.released.set(self.released.get() + 1);
            Ok(())
        }
    }

    impl EngineServices for NestTracker {
        fn subtransaction_ended(&self, rolled_back: bool) {
            self.sub_ended.borrow_mut().push(rolled_back);
        }
    }

    #[test]
    fn attempt_unwinds_and_aborts_level_on_panic() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrapped");
        let tracker = NestTracker::default();
        let rng = Cell::new(0u128);
        let mut txn = MemTxn::new();
        let se = SessionEnv::new(env, IoConfig::default(), &tracker, &tracker, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = attempt(&mut cx, |_| true, |_| -> pgarbor_common::Result<()> { panic!("boom") });
        }));
        assert!(caught.is_err());
        assert_eq!(tracker.pushed.get(), 1);
        assert_eq!(tracker.popped.get(), 1);
        assert_eq!(tracker.released.get(), 0);
        assert_eq!(*tracker.sub_ended.borrow(), vec![true]);
    }
}
