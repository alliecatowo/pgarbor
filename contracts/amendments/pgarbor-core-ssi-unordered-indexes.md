# Serializable reads of indexes that are not searched by key range

The SSI tracker knows key ranges. A GiST or SP-GiST search visits entries in row order, so its range was the
whole index and every insert conflicted with every search.

- `SsiTracker::{on_search, on_index_key}` keep the conditions of such a search and the keys stored in such an
  index as opaque `ssi::IndexItem`s, and return those of concurrent transactions. `pgarbor_exec`
  (`index_method::serializable`) applies the operators and reports conflicts with
  `conflict_with_writer` / `conflict_with_reader`. PostgreSQL locks index pages; both find every real conflict.
- `Txn::set_untracked_reads` lets a scan look at rows the query does not ask for. The heap scan above such a
  search reports only the rows that pass the recheck (`note_read`).
- A GIN search reads the key `[index oid]`, which stands for the pending list; an insert writes it while
  `fastupdate` is on.
- Unique checks, row locks and existence checks of writes are no reads (`TxnKv::get_untracked`).
- `pgarbor_plan`: `ProbeTest::{Op, AnyOf}` carry their operator (`op`).
- More than `MAX_READ_RANGES` ranges collapse within the relation that has the most, not across relations.
