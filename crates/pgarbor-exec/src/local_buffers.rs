//! The pages of temporary tables a session keeps pinned (PostgreSQL `storage/buffer/localbuf.c`).
//!
//! A scan of a temporary table pins the page of the row it is positioned on until it moves on or ends; an
//! open cursor keeps its scan, so it keeps the pin. A session may pin `temp_buffers` distinct pages: one
//! more is `GetLocalVictimBuffer`'s "no empty local buffer available". As in PostgreSQL, `temp_buffers`
//! cannot change once a temporary table has been accessed.
use crate::context::{ExecContext, SessionKey};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cell::RefCell;
use std::collections::HashMap;

/// PG's default, 8 MB of pages.
const DEFAULT_PAGES: usize = 1024;

type SessionPins = HashMap<SessionKey, HashMap<(Oid, u32), u32>>;

thread_local! {
    /// Pins of each pinned page of each session.
    static PINNED: RefCell<SessionPins> = RefCell::new(HashMap::new());
}

/// One scan's pin; dropping it releases the page.
pub(crate) struct TempPin {
    session: SessionKey,
    table: Oid,
    limit: usize,
    page: Option<u32>,
}

impl TempPin {
    /// For a scan of temporary table `table`, which this access makes the session's first use or a later one.
    pub(crate) fn new(cx: &ExecContext, table: Oid) -> TempPin {
        cx.se.guc.temp_buffers_used();
        let pages = cx.se.guc.get("temp_buffers").and_then(|v| crate::memory_model::bytes(&v)).map(|b| b / 8192);
        TempPin { session: cx.se.services.session_key(), table, limit: pages.unwrap_or(DEFAULT_PAGES), page: None }
    }

    /// Move the pin to the page of row `rowid`.
    pub(crate) fn move_to(&mut self, rowid: u64) -> Result<()> {
        let at = pgarbor_types::tid::block_and_offset(&pgarbor_types::tid::from_rowid(rowid)?)?.0;
        if self.page == Some(at) {
            return Ok(());
        }
        self.release();
        PINNED.with(|p| {
            let mut all = p.borrow_mut();
            let pages = all.entry(self.session).or_default();
            if !pages.contains_key(&(self.table, at)) && pages.len() >= self.limit {
                return Err(PgError::new(SqlState::INSUFFICIENT_RESOURCES, "no empty local buffer available"));
            }
            *pages.entry((self.table, at)).or_insert(0) += 1;
            Ok(())
        })?;
        self.page = Some(at);
        Ok(())
    }

    pub(crate) fn release(&mut self) {
        let Some(at) = self.page.take() else { return };
        // The thread may be ending, and the pins with it.
        let _ = PINNED.try_with(|p| {
            let mut all = p.borrow_mut();
            if let Some(pages) = all.get_mut(&self.session) {
                if let Some(count) = pages.get_mut(&(self.table, at)) {
                    *count -= 1;
                    if *count == 0 {
                        pages.remove(&(self.table, at));
                    }
                }
                if pages.is_empty() {
                    all.remove(&self.session);
                }
            }
        });
    }
}

impl Drop for TempPin {
    fn drop(&mut self) {
        self.release();
    }
}
