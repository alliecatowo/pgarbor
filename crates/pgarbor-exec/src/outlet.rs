//! Rows that leave a query before it has ended. PostgreSQL hands each row to the client as the plan
//! produces it, so a query that fails later has already sent them. Here they go out in batches: a
//! result smaller than one batch is returned whole, as if there were no outlet.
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
    /// Pass `rows` on, after the notices raised so far. An error ends the query.
    fn put(&mut self, cx: &mut ExecContext, rows: Vec<Row>) -> Result<()>;
}

pub type SharedOutlet = Rc<RefCell<dyn RowOutlet>>;

/// [`PlanStream::fetch`] that hands full batches to `outlet`. Returns the last batch, which the caller
/// delivers. When the query fails, the rows it produced before that are put first.
pub fn fetch_through(
    stream: &mut PlanStream,
    cx: &mut ExecContext,
    limit: Option<usize>,
    outlet: &SharedOutlet,
) -> Result<Vec<Row>> {
    let mut left = limit;
    loop {
        let want = left.map_or(BATCH, |n| n.min(BATCH));
        match stream.fetch(cx, Some(want)) {
            Ok(rows) => {
                if stream.is_done() || left == Some(rows.len()) {
                    return Ok(rows);
                }
                left = left.map(|n| n - rows.len());
                outlet.borrow_mut().put(cx, rows)?;
            }
            Err(error) => {
                let partial = stream.take_partial();
                // A statement that is about to be run again must not have sent anything.
                if !(partial.is_empty() && is_catalog_retry(&error)) {
                    outlet.borrow_mut().put(cx, partial)?;
                }
                return Err(error);
            }
        }
    }
}
