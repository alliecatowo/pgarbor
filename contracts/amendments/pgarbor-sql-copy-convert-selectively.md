# Amendment: COPY `convert_selectively` option

Crate: pgarbor-sql (IR `CopyOptions`), used by pgarbor-exec (`copy.rs`).

PostgreSQL 18.6 `copy.c` accepts `convert_selectively` in COPY (documented in the source as undocumented and
not for users). COPY FROM then converts only the listed columns: the input field of every other column is
ignored and the column stays NULL. A duplicate is `42601 conflicting or redundant options` at the second
option; a column that the COPY does not transfer is `42703 selected column "x" not referenced by COPY`.

Change: `CopyOptions` gains `convert_selectively: Option<Vec<i16>>` (`None` = the option is absent). An omitted or
empty list converts every column, as `CopyGetAttnums` does for NIL. The
binder resolves the list to attribute numbers; the executor skips the fields of other columns.
