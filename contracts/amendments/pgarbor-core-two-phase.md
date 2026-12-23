# Two-phase commit

Additive: `pgarbor_core::twophase` (`PreparedInfo`, `Txn::prepare_two_phase`, `Engine::prepared_transactions`,
`prepared_transaction`, `finish_prepared`), `OpenOptions::max_prepared_transactions` (default 0),
`pgarbor serve --max-prepared-transactions`, `SessionInfo::prepared_xacts`.

## File format
Records live in the directory under meta keys `prepared:<gid>`. The first byte is the record format, then
the branch id. Writing one sets required feature bit 35 (`FEATURE_PREPARED_XACTS`), so a build that does
not know the records refuses the file instead of writing rows they have locked. The bit stays. Files
without it are unchanged; there is nothing to upgrade.

`COMMIT PREPARED` applies the writes and removes the record in one storage transaction.

## Branches
A prepared transaction belongs to its branch and database. A branch made or compared while it waits does
not contain its writes (they are not committed). The branch cannot be deleted or reset until it is
resolved, and its database cannot be dropped or copied (55006). An export does not carry it. Identifiers
are unique across the file; `pg_prepared_xacts` lists those of the session's branch.

## Known gap
The record of a serializable transaction holds its read ranges and written keys. After a restart it counts
as having a conflict out, as in PostgreSQL, so a transaction that reads what it wrote is canceled. Searches of
indexes without an order are stored as the index only: any later use of the index conflicts.
