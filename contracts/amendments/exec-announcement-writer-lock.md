# pgarbor-exec: naming the subtransaction that announced a row

`ExecTxn` gains `writer_id() -> (u64, u32)`: the transaction id and current subtransaction id (the
default, for single-session implementations, is `(0, 0)`).

Why: a check that meets an announced row must wait only as long as that version can still commit.
The announcer locks a key made of these ids, which `ROLLBACK TO SAVEPOINT` releases together with
the announcement, and puts the key in front of the announced row. A lock per row is taken by the
first subtransaction that writes it, so it outlives the rollback of a later version.

`ExecTxn` also regains `holds_key` (default false): an ON CONFLICT probe that has to wait gives up
the unique keys it looked up, but not those the transaction already held.
