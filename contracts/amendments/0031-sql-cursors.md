# 0031 — Simple Query SQL cursors (AIW-3)

Extend SQL-01 (parser.rs and cursor.rs) with a located Simple Query batch parser.
Share the existing strict_check.rs ColId validator with cursor name parsing.
Extend API-07 (simple_query.rs), API-12 (portal.rs) and API-06 (txn_block.rs)
to admit read-only DECLARE, FETCH, MOVE and CLOSE in the session. This supersedes
the embedded cursor exclusion for these commands. The executor still receives
ordinary queries only. Extended protocol parsing remains unchanged.

Materialize typed rows at declaration. Positions and explicit closes survive
savepoint rollback, while new cursors belong to their creating subtransaction.
Only committed WITH HOLD cursors survive transaction end. Session teardown and
DISCARD ALL release them. Evaluation timing and memory use differ from streaming.
AIW-26 covers streaming, AIW-27 locking, AIW-28 metadata and protocol integration,
and AIW-29 differential validation on feature/sql-cursors.
