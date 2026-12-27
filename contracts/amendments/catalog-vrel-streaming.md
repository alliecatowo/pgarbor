# catalog: lazy streaming virtual relation iteration

Amends `contracts/crates/pgarbor-catalog.md` (virtual relations).

## Changes
- Extend `VirtualRelation` with a defaulted `scan_stream(ctx, req, emit)` method taking
  `&mut dyn FnMut(Row) -> Result<ControlFlow<()>>`. Existing producers keep working unchanged.
- Add `vrel::scan_stream` and `vrel::scan_limit(ctx, oid, req, limit)`. `vrel::scan` delegates to
  `scan_limit(..., None)`. Row shape validation and `rows_produced_on_this_thread()` run per
  emitted row, so `LIMIT 1` stops after producing exactly 1 row.
- Override `scan_stream` in `pg_proc`, `pg_aggregate`, `pg_operator`, `pg_cast`, `pg_type`,
  `pg_enum`, `pg_class`, `pg_attribute`, and `pg_attrdef` so callers stop immediately on `Break`.
- On-disk format is unchanged.
