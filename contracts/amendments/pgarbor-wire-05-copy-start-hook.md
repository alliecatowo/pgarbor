Status: LANDED (wire-copy lane, 2026-12-21).
Crates: pgarbor-exec (copy.rs, CONTRACT trait), pgarbor (lib.rs), pgarbor-wire (copy.rs, connection.rs, simple_query.rs)
Leases: WIR-13 (copy), WIR-11 (simple_query)
Supersedes the wire-side part of amendment pgarbor-wire-01 (items a and b).

# pgarbor-wire-05: COPY start hook and wire channel install

## Change
1. `pgarbor_exec::copy::CopyChannel` gains a defaulted method
   `fn start(&mut self, direction: CopyDirection, binary: bool, column_count: usize) -> Result<()>`.
   The default does nothing, so `MemChannel`, `NoCopyChannel` and file endpoints are unchanged.
   `execute_copy` calls it once per COPY, after the column list is resolved and before the first
   read or write: `COPY ... TO` with `column_count` = table columns or query output columns,
   `COPY ... FROM` with the target column count.
2. `pgarbor` re-exports `CopyDirection` and `copy_in_multi_statement(sql) -> bool`.
3. `pgarbor_wire::copy::WireCopyChannel` implements `CopyChannel`. `start` sends CopyInResponse or
   CopyOutResponse with overall format `binary as u8` and one format code per column, then flushes.
   `install` boxes the channel into the session and returns the handle kept in `SessionCtx::copy`.
4. A Query string with several statements that contains COPY fails with
   `PgError::unimplemented("WIR-13", ..)` before anything runs. Ordering COPY data against earlier
   statements' results needs the streaming interface of amendment pgarbor-wire-01 item (c).

## Not covered
- A COPY FROM STDIN that fails mid-stream on the server side does not yet drain the client's
  remaining CopyData before the ErrorResponse. Needs a check against PG 18.6 before it is changed.
- Extended-protocol COPY uses the same channel; it is a single statement, so item 4 does not apply.
