# DDL reads the latest rows under a transaction snapshot

`ExecTxn::begin_table_read(tables)` joins `ensure_rewrite_snapshot`: for CREATE INDEX and ALTER TABLE
follow-ups it puts the latest data in the snapshot's place (ended with `end_latest_read`), as
PostgreSQL reads with a fresh snapshot there. Core keeps which tables were indexed that way
(`Txn::indexed_later`, so the planner leaves their indexes alone until the transaction ends) and hides
the old rows of relations the transaction emptied or rewrote from its own snapshot.
