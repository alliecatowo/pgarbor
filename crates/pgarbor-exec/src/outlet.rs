//! Rows that leave a query before it has ended. PostgreSQL hands each row to the client as the plan
//! produces it, so a query that fails later has already sent them. Here they go out in batches: a
//! result smaller than one batch that raises no notice is returned whole, as if there were no outlet.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::Result;

use crate::context::ExecContext;
use crate::error::is_catalog_retry;
use crate::runtime::{PlanStream, Row};

/// Rows of one batch.
const BATCH: usize = 256;

/// Where the rows of the client's own query go while it runs.
pub trait RowOutlet {
    /// Pass `rows` on with the notices raised so far. The first `early` of them were raised before
    /// the query ran; `marks` ([`PlanStream`]) says before which row each later one was. An error
    /// ends the query.
    fn put(&mut self, cx: &mut ExecContext, rows: Vec<Row>, early: usize, marks: &[(usize, usize)]) -> Result<()>;
}

pub type SharedOutlet = Rc<RefCell<dyn RowOutlet>>;

/// [`PlanStream::fetch`] that hands full batches to `outlet`. Returns the last batch, which the caller
/// delivers, or nothing when notices belong between its rows and it has been put here. When the query fails, the rows it produced before that are put first.
pub fn fetch_through(
    stream: &mut PlanStream,
    cx: &mut ExecContext,
    limit: Option<usize>,
    outlet: &SharedOutlet,
) -> Result<Vec<Row>> {
    let mut left = limit;
    let mut early = cx.se.notices.borrow().len();
    loop {
        let want = left.map_or(BATCH, |n| n.min(BATCH));
        match stream.fetch(cx, Some(want)) {
            Ok(rows) => {
                let last = stream.is_done() || left == Some(rows.len());
                let marks = stream.take_notice_marks();
                if last && marks.is_empty() {
                    return Ok(rows);
                }
                left = left.map(|n| n - rows.len());
                outlet.borrow_mut().put(cx, rows, std::mem::take(&mut early), &marks)?;
                if last {
                    return Ok(Vec::new());
                }
            }
            Err(error) => {
                let partial = stream.take_partial();
                // A statement that is about to be run again must not have sent anything.
                if !(partial.is_empty() && is_catalog_retry(&error)) {
                    outlet.borrow_mut().put(cx, partial, early, &stream.take_notice_marks())?;
                }
                return Err(error);
            }
        }
    }
}
