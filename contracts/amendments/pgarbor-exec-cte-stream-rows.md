# pgarbor-exec: `RowSource::stream_rows`

`RowSource` gains `stream_rows(&mut self)` (default no-op; wrappers forward it). It is called on the
body of a data-modifying CTE: `ModifyTable` then changes one row per `next`, as PostgreSQL does when a
reader pulls the CTE, instead of running the whole statement on the first `next`. The input is still
read in full first. MERGE still runs as a whole.
