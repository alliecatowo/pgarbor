# Statement read view (issue #87)

A statement's query scans must not see the statement's own writes (PostgreSQL's command id), so a
data-modifying CTE's siblings and `RETURNING` sub-queries read the old rows.

- `pgarbor_core`: `overlay::ReadView`, `Overlay::{open_view, view_get, view_scan}`,
  `TxnKv::{open_read_view, get_in, scan_in}`.
- `pgarbor_exec`: `ExecTxn::{open_read_view, view_get, view_scan_vec}` (defaulted),
  `StmtState::view`, `Runtime::modified_rows`, `HeapCursor::for_query`,
  `rowstore::get_row_for_query`.

Only query scans read through the view. Unique checks, row locks, foreign keys and index builds
read the latest version. Volatile functions clear the view for the duration of the call.
