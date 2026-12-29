# sql, exec: `FORMAT JSON ENCODING` preserves the declared UTF encoding

Amends `contracts/amendments/pgarbor-sql-sqljson-constructors.md`.

`JsonCtorKind::Format` replaces `encoding: bool` with `encoding: Option<u8>`:

- `None`: `FORMAT JSON` with no `ENCODING` clause (or implicit format).
- `Some(8)`: `FORMAT JSON ENCODING UTF8`.
- `Some(16)` / `Some(32)`: `FORMAT JSON ENCODING UTF16` / `UTF32`.

Matching PostgreSQL 18.7 (`mbutils.c:575` `pg_convert`):

- Binding, `PREPARE`, and `CREATE VIEW` accept `ENCODING UTF16` and `ENCODING UTF32`.
- Deparsing (`ruleutils`) preserves `FORMAT JSON ENCODING UTF16` / `UTF32`.
- Evaluating `NULL::bytea` returns SQL `NULL`.
- Evaluating non-NULL `bytea` raises SQLSTATE `22023` (`invalid source encoding name "UTF16"` /
  `invalid source encoding name "UTF32"`).

The former `0A000` (`SQL-10`) binder stub for `UTF16`/`UTF32` is removed.
