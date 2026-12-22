# pgarbor-core: announcing uncommitted items

`Txn` gains `announce(key, item, value)` and `announced_by_others(key)`. An announcement is visible to
other transactions of the same branch and database until its writer ends, or rolls back the
subtransaction that made it. Core does not interpret the bytes and takes no lock for them.

Why: an exclusion constraint check must see rows that other transactions have written but not
committed. Without that, checks could only be made safe by holding one lock per constraint until the
end of the transaction, which deadlocks writers whose rows could coexist. PostgreSQL gets this from
index entries of in-progress rows.

`ExecTxn` mirrors the two methods (defaults that do nothing, for single-session implementations) and
drops `holds_key`.
