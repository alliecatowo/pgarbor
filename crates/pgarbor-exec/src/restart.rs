//! What a statement changes outside the transaction's rows, undone with them when the statement is given up to
//! be run again (amendment pgarbor-restart-01): settings, NOTIFY, large object descriptors and cursors.

use crate::context::ExecContext;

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
