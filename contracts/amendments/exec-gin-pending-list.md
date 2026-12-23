# GIN pending list (exec)

`pgarbor-core` gains `PendingList` and `Txn::pending_list(index, change)`, and `pgarbor-exec`'s `Txn` trait the
matching `pending_list`: the page count of a GIN index's pending list, kept by the algorithm of PostgreSQL's
`ginfast.c`. An insert or update adds to it while `fastupdate` is on and merges it when it passes
`gin_pending_list_limit`. `gin_clean_pending_list`, VACUUM, TRUNCATE and an index build empty it. It is not
transactional, as in PostgreSQL. It is held in memory only: after the database is opened again the list reads
empty. The index entries themselves are in the tree from the start, so scans do not depend on it.
