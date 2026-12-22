# pgarbor-core: SERIALIZABLE note in ARCHITECTURE

ARCHITECTURE calls the SSI tracker (TXN-11) "experimental". SERIALIZABLE now runs serializable
snapshot isolation: a transaction's first snapshot is registered atomically with the tracker, an
aborted or dropped transaction finishes its SSI record, and READ ONLY DEFERRABLE waits for a safe
snapshot. It runs on a REPEATABLE READ snapshot as before. The remaining differences from
PostgreSQL are listed in `docs/compatibility/KNOWN_GAPS.md`.
