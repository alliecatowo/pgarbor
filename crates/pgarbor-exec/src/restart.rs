//! What a statement changes outside the transaction's rows, undone with them when the statement is given up to
//! be run again (amendment pgarbor-restart-01): settings, NOTIFY, large object descriptors and cursors.

use crate::context::ExecContext;

/// The level opened before an attempt.
#[must_use = "an attempt is ended"]
pub struct Level {
    settings: bool,
}

/// `settings`: false for a CALL or DO that may end the transaction, which settings levels do not outlive.
pub fn begin(cx: &mut ExecContext, settings: bool) -> pgarbor_common::Result<Level> {
    if settings {
        cx.se.guc.push_nest()?;
    }
    crate::large_object::begin_block(cx.se.services.backend_pid());
    cx.se.services.subtransaction_started();
    crate::cursors::begin_level(cx.se.services.session_key(), None);
    Ok(Level { settings })
}

pub fn end(cx: &mut ExecContext, level: Level, abandoned: bool) -> pgarbor_common::Result<()> {
    crate::large_object::end_block(cx.se.services.backend_pid(), abandoned);
    cx.se.services.subtransaction_ended(abandoned);
    crate::cursors::end_block(cx.se.services.session_key(), abandoned);
    // A statement that ended the transaction it began in (CONCURRENTLY, COMMIT in a procedure) left its
    // settings level behind with it.
    match level.settings && !cx.stmt.ended_transaction {
        true if abandoned => cx.se.guc.pop_nest(),
        true => cx.se.guc.release_nest(),
        false => Ok(()),
    }
}
