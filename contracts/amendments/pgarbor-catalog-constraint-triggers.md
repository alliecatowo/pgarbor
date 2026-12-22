# catalog: constraints know the OIDs of their triggers

`Constraint::triggers` holds an OID for every trigger PostgreSQL makes to enforce a constraint (four for a foreign key, one
for a deferrable key), taken right after that of the constraint. `trigger_name` gives their names, which decide the order
triggers fire in and show in `EXPLAIN ANALYZE` and in `permission denied: "..." is a system trigger`. Constraints stored
before have none and keep using their own OID. A key of a partitioned table has one set, not one per partition, and
`pg_trigger` still does not list these triggers.

`TriggerStats` (exec) counts per result relation as PostgreSQL does: a table two parts of a statement change is there twice,
and an inheritance parent is there as the table named and as a table with rows. AFTER triggers belong to the first one.

`ExecTxn::is_own_xid` tells whether a row version was written by this transaction. An UPDATE of one always queues the foreign
key check (PG `RI_FKey_fk_upd_check_required`).
