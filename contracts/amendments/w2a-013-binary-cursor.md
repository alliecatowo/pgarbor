# Binary SQL cursors (DECLARE ... BINARY CURSOR)

Extends amendment 0031. `DECLARE` accepts `BINARY` in any keyword order (PG `DECLARE` synopsis)
and stores it on the cursor. Until now it was rejected with `0A000`.

* `pg_cursors.is_binary` reports the cursor's flag.
* A FETCH or MOVE from a binary cursor returns its columns in binary format over the Simple Query
  protocol, as PostgreSQL does (`PerformCursorOpen` sets the portal's result format at DECLARE).
  MOVE returns only a tag, so it is unaffected.
* Extended-protocol FETCH is still unsupported; a Bind result format on a FETCH is not applied yet.

CONTRACT change: `StatementOutput` gains `result_formats: Vec<FormatCode>`. Same rules as the Bind
message: empty means all text, one entry means every column, otherwise one per column. Only
`Rows` results use it, and only the binary cursor FETCH sets it. Every other statement leaves it
empty. The wire layer (`result_encode`) encodes and describes rows with these formats.
